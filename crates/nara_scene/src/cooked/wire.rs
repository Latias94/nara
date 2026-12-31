use std::collections::BTreeMap;

use nara_core::wire::ByteReader;

use nara_asset::{AssetProductRef, cooked::MAX_NPAK_ENTRY_BYTES};
use nara_core::EntityUuid;
use uuid::Uuid;

use nara_scene_data::AnimationTargetBindings;

use super::CookedSceneError;

pub(crate) const MAGIC: &[u8; 4] = b"NSCN";
pub(crate) const PREFAB_MAGIC: &[u8; 4] = b"NPRF";
pub(crate) const VERSION: u16 = 1;
pub(crate) const UUID_LEN: usize = 16;
pub(crate) const PRODUCT_REF_LEN: usize = 32;
pub(crate) const ENTITY_ROW_LEN: usize = UUID_LEN + 4;
pub(crate) const COLUMN_HEADER_LEN: usize = 8 + 32 + 4 + 4;
pub(crate) const COLUMN_ROW_HEADER_LEN: usize = 4 + 4;
pub(crate) const MAX_COMPONENT_COLUMNS: usize = 16_384;
pub(crate) const MAX_ASSET_REFS: usize = 1024 * 1024;
pub(crate) const MAX_ANIMATION_SCOPES: usize =
    nara_scene_data::prefab_identity::MAX_EXPANDED_ENTITIES;
pub(crate) const MAX_ANIMATION_BINDINGS: usize = 1024 * 1024;
pub(crate) const ROOT_PARENT: i32 = -1;

#[derive(Debug, Clone, Copy)]
pub(crate) struct EntityRow {
    pub(crate) id: EntityUuid,
    pub(crate) parent: Option<usize>,
}

#[derive(Debug)]
pub(crate) struct Column<'a> {
    pub(crate) type_hash: u64,
    pub(crate) schema_hash: [u8; 32],
    pub(crate) row_count: usize,
    #[cfg(feature = "runtime")]
    pub(super) remaining_at_start: usize,
    data: &'a [u8],
}

impl<'a> Column<'a> {
    #[cfg(feature = "runtime")]
    pub(crate) const fn data(&self) -> &'a [u8] {
        self.data
    }

    pub(crate) fn read_rows(
        &self,
        entity_count: usize,
        mut read: impl FnMut(usize, &[u8]) -> Result<(), CookedSceneError>,
    ) -> Result<(), CookedSceneError> {
        let mut data = Reader::new(self.data);
        let mut previous = None;
        for _ in 0..self.row_count {
            let entity = data.read_u32()? as usize;
            let size = data.read_u32()? as usize;
            if entity >= entity_count || previous.is_some_and(|previous| previous >= entity) {
                return Err(CookedSceneError::Format(
                    "invalid column entity order or index",
                ));
            }
            // The column is already bounded by the product slice and its byte budget.
            read(entity, data.take(size)?)?;
            previous = Some(entity);
        }
        data.finish()
    }
}

const RETIRED_CAMERAS: [&str; 15] = [
    "nara.Camera2dSource",
    "nara.Camera3dSource",
    "nara.Projection3dSource",
    "nara.Camera2d",
    "nara.Camera3d",
    "nara.CameraBrain2d",
    "nara.CameraBrain3d",
    "nara.VirtualCamera2d",
    "nara.VirtualCamera3d",
    "nara.CameraRig2d",
    "nara.CameraFraming2d",
    "nara.CameraBounds2d",
    "nara.CameraShake2d",
    "nara.CameraShake3d",
    "nara.CameraLens3d",
];

pub(crate) fn type_hash(component_id: &str) -> u64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nara.nscn.component-id.v1\0");
    hasher.update(component_id.as_bytes());
    let hash = hasher.finalize();
    u64::from_le_bytes(*hash.as_bytes().first_chunk().expect("hash width"))
}

pub(crate) fn schema_digest<'a>(
    columns: impl IntoIterator<Item = (u64, &'a [u8; 32])>,
) -> [u8; 16] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nara.nscn.schema-set.v1\0");
    for (type_hash, schema_hash) in columns {
        hasher.update(&type_hash.to_le_bytes());
        hasher.update(schema_hash);
    }
    let hash = hasher.finalize();
    *hash.as_bytes().first_chunk().expect("hash width")
}

pub(crate) struct Reader<'a>(ByteReader<'a>);

impl<'a> Reader<'a> {
    pub(crate) const fn new(bytes: &'a [u8]) -> Self {
        Self(ByteReader::new(bytes))
    }

    pub(super) fn product(bytes: &'a [u8]) -> Result<Self, CookedSceneError> {
        if bytes.len() > MAX_NPAK_ENTRY_BYTES {
            return Err(CookedSceneError::Format(
                "cooked product exceeds the byte limit",
            ));
        }
        Ok(Self::new(bytes))
    }

    pub(crate) fn versioned(&mut self, magic: &[u8; 4]) -> Result<(), CookedSceneError> {
        if &self.read_array()? != magic {
            return Err(CookedSceneError::Format("invalid signature"));
        }
        let version = self.read_u16()?;
        if version != VERSION {
            return Err(CookedSceneError::UnsupportedVersion(version));
        }
        let flags = self.read_u16()?;
        if flags != 0 {
            return Err(CookedSceneError::UnsupportedFlags(flags));
        }
        Ok(())
    }

    pub(crate) fn read_array<const WIDTH: usize>(
        &mut self,
    ) -> Result<[u8; WIDTH], CookedSceneError> {
        self.0.array().map_err(|_| CookedSceneError::Truncated)
    }

    pub(crate) fn take(&mut self, len: usize) -> Result<&'a [u8], CookedSceneError> {
        self.0.take(len).map_err(|_| CookedSceneError::Truncated)
    }

    fn read_u16(&mut self) -> Result<u16, CookedSceneError> {
        self.0.u16().map_err(|_| CookedSceneError::Truncated)
    }

    pub(crate) fn read_u32(&mut self) -> Result<u32, CookedSceneError> {
        self.0.u32().map_err(|_| CookedSceneError::Truncated)
    }

    pub(crate) fn read_i32(&mut self) -> Result<i32, CookedSceneError> {
        self.0.i32().map_err(|_| CookedSceneError::Truncated)
    }

    pub(crate) fn read_uuid(&mut self) -> Result<EntityUuid, CookedSceneError> {
        EntityUuid::try_from_uuid(Uuid::from_bytes(self.read_array()?))
            .map_err(|_| CookedSceneError::Format("nil entity UUID"))
    }

    pub(crate) fn expect_minimum(
        &self,
        count: usize,
        item_len: usize,
    ) -> Result<(), CookedSceneError> {
        if count > self.0.remaining() / item_len {
            return Err(CookedSceneError::Truncated);
        }
        Ok(())
    }

    pub(crate) fn asset_tables(
        &mut self,
    ) -> Result<(Vec<AssetProductRef>, Vec<AssetProductRef>), CookedSceneError> {
        let immediate = self.assets()?;
        let deferred = self.assets()?;
        let (mut i, mut j) = (0, 0);
        while i < immediate.len() && j < deferred.len() {
            match immediate[i].cmp(&deferred[j]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    return Err(CookedSceneError::Format(
                        "asset product reference cannot be both immediate and deferred",
                    ));
                }
            }
        }
        Ok((immediate, deferred))
    }

    pub(crate) fn assets(&mut self) -> Result<Vec<AssetProductRef>, CookedSceneError> {
        let count = self.read_u32()? as usize;
        if count > MAX_ASSET_REFS {
            return Err(CookedSceneError::Format(
                "too many asset product references",
            ));
        }
        self.expect_minimum(count, PRODUCT_REF_LEN)?;
        let mut assets = reserved(count)?;
        for _ in 0..count {
            let reference = AssetProductRef::from_bytes(self.read_array()?)
                .map_err(|_| CookedSceneError::Format("invalid asset product reference"))?;
            if assets.last().is_some_and(|previous| *previous >= reference) {
                return Err(CookedSceneError::Format(
                    "asset product references must be strictly ascending",
                ));
            }
            assets.push(reference);
        }
        Ok(assets)
    }

    pub(crate) fn entities(&mut self, count: usize) -> Result<Vec<EntityRow>, CookedSceneError> {
        self.expect_minimum(count, ENTITY_ROW_LEN)?;
        let mut entities = reserved::<EntityRow>(count)?;
        for _ in 0..count {
            let id = self.read_uuid()?;
            if entities.last().is_some_and(|previous| previous.id >= id) {
                return Err(CookedSceneError::Format(
                    "entity IDs must be strictly ascending",
                ));
            }
            let parent = self.read_i32()?;
            let parent = match parent {
                ROOT_PARENT => None,
                parent if parent >= 0 && (parent as usize) < count => Some(parent as usize),
                _ => return Err(CookedSceneError::InvalidParent { entity: id, parent }),
            };
            entities.push(EntityRow { id, parent });
        }
        // Strictly decreasing parent indices prove acyclicity without scratch storage.
        if entities
            .iter()
            .enumerate()
            .any(|(slot, row)| row.parent.is_some_and(|parent| parent >= slot))
        {
            hierarchy_order(
                count,
                |slot| entities[slot].parent,
                |slot| CookedSceneError::HierarchyCycle(entities[slot].id),
            )?;
        }
        Ok(entities)
    }

    pub(crate) fn columns(
        &mut self,
        count: usize,
        entity_count: usize,
    ) -> Result<Vec<Column<'a>>, CookedSceneError> {
        if count > MAX_COMPONENT_COLUMNS {
            return Err(CookedSceneError::Format("too many component columns"));
        }
        self.expect_minimum(count, COLUMN_HEADER_LEN)?;
        let mut columns = reserved::<Column<'a>>(count)?;
        static RETIRED: std::sync::LazyLock<BTreeMap<u64, &'static str>> =
            std::sync::LazyLock::new(|| {
                let retired =
                    ["nara.Transform2d", "nara.Transform3d"].map(|id| (type_hash(id), id));
                let cameras = RETIRED_CAMERAS.map(|id| (type_hash(id), id));
                retired.into_iter().chain(cameras).collect()
            });
        for _ in 0..count {
            let type_hash = u64::from_le_bytes(self.read_array()?);
            if let Some(&component) = RETIRED.get(&type_hash) {
                return Err(CookedSceneError::RetiredComponent { component });
            }
            if columns
                .last()
                .is_some_and(|previous| previous.type_hash >= type_hash)
            {
                return Err(CookedSceneError::Format(
                    "component columns must be strictly ascending",
                ));
            }
            let schema_hash = self.read_array()?;
            let row_count = self.read_u32()? as usize;
            let byte_len = self.read_u32()? as usize;
            if row_count == 0
                || row_count > entity_count
                || row_count > byte_len / COLUMN_ROW_HEADER_LEN
            {
                return Err(CookedSceneError::Format(
                    "invalid component column row count",
                ));
            }
            let column = Column {
                type_hash,
                schema_hash,
                row_count,
                #[cfg(feature = "runtime")]
                remaining_at_start: self.0.remaining(),
                data: self.take(byte_len)?,
            };
            column.read_rows(entity_count, |_, _| Ok(()))?;
            columns.push(column);
        }
        Ok(columns)
    }

    pub(crate) fn animation_targets(
        &mut self,
        entity_count: usize,
    ) -> Result<AnimationTargetBindings, CookedSceneError> {
        let scope_count = self.read_u32()? as usize;
        if scope_count > MAX_ANIMATION_SCOPES
            || scope_count
                > entity_count.saturating_mul(AnimationTargetBindings::MAX_SCOPES_PER_PLAYER)
        {
            return Err(CookedSceneError::Format("too many animation target scopes"));
        }
        self.expect_minimum(scope_count, 4 + UUID_LEN * 2)?;
        let mut scopes = reserved(scope_count)?;
        let mut remaining_bindings = MAX_ANIMATION_BINDINGS;
        for _ in 0..scope_count {
            let count = self.read_u32()? as usize;
            if count == 0 {
                return Err(CookedSceneError::Format("empty animation target scope"));
            }
            remaining_bindings = remaining_bindings
                .checked_sub(count)
                .ok_or(CookedSceneError::Format("too many animation bindings"))?;
            self.expect_minimum(count, UUID_LEN * 2)?;
            let mut scope = BTreeMap::new();
            for _ in 0..count {
                let local = self.read_uuid()?;
                let expanded = self.read_uuid()?;
                if scope.insert(local, expanded).is_some() {
                    return Err(CookedSceneError::Format("duplicate local animation target"));
                }
            }
            scopes.push(scope);
        }
        let player_count = self.read_u32()? as usize;
        if player_count == 0 && scope_count != 0 {
            return Err(CookedSceneError::Format(
                "animation target scopes have no owners",
            ));
        }
        if player_count > entity_count {
            return Err(CookedSceneError::Format("too many animation target owners"));
        }
        self.expect_minimum(player_count, UUID_LEN + 4)?;
        let mut players = BTreeMap::new();
        for _ in 0..player_count {
            let owner = self.read_uuid()?;
            let count = self.read_u32()? as usize;
            self.expect_minimum(count, 4)?;
            if !(1..=AnimationTargetBindings::MAX_SCOPES_PER_PLAYER).contains(&count) {
                return Err(CookedSceneError::Format("invalid animation scope count"));
            }
            let mut order = reserved(count)?;
            for _ in 0..count {
                order.push(self.read_u32()?);
            }
            if players.insert(owner, order).is_some() {
                return Err(CookedSceneError::Format("duplicate animation target owner"));
            }
        }
        AnimationTargetBindings::from_parts(scopes, players).ok_or(CookedSceneError::Format(
            "invalid animation target bindings",
        ))
    }

    pub(crate) fn finish(self) -> Result<(), CookedSceneError> {
        if !self.0.is_empty() {
            return Err(CookedSceneError::Format("unexpected trailing bytes"));
        }
        Ok(())
    }
}

pub(super) fn reserved<T>(count: usize) -> Result<Vec<T>, CookedSceneError> {
    let mut values = Vec::new();
    values.try_reserve_exact(count)?;
    Ok(values)
}

pub(super) fn hierarchy_order(
    count: usize,
    parent: impl Fn(usize) -> Option<usize>,
    cycle: impl Fn(usize) -> CookedSceneError,
) -> Result<Vec<usize>, CookedSceneError> {
    let mut visited_by = reserved(count)?;
    visited_by.resize(count, usize::MAX);
    let mut order = reserved(count)?;
    for origin in 0..count {
        let start = order.len();
        let mut next = Some(origin);
        while let Some(index) = next {
            let visitor = &mut visited_by[index];
            if *visitor == origin {
                return Err(cycle(index));
            }
            if *visitor != usize::MAX {
                break;
            }
            *visitor = origin;
            order.push(index);
            next = parent(index);
        }
        order[start..].reverse();
    }
    Ok(order)
}

#[cfg(test)]
#[test]
fn late_empty_retired_column_precedes_row_validation() {
    let mut bytes = Vec::new();
    bytes.extend(0_u64.to_le_bytes());
    bytes.extend([0; 32]);
    bytes.extend(1_u32.to_le_bytes());
    bytes.extend(8_u32.to_le_bytes());
    bytes.extend([0; 8]);
    let component = RETIRED_CAMERAS[0];
    bytes.extend(type_hash(component).to_le_bytes());
    bytes.extend([0; 40]);
    assert!(
        matches!(Reader::new(&bytes).columns(2,1),Err(CookedSceneError::RetiredComponent{component:id})if id==component)
    );
}
