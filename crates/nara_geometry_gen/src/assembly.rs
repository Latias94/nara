//! Multi-slot pure-CPU 3D mesh assembly, compaction, sockets, and GLB export.

use std::collections::HashMap;

use nara_asset_formats::model::{GlbExportMaterial, GlbExportMesh, MeshAsset, export_scene_to_glb};
use nara_core::{Aabb3d, Affine3A, Mat4};

use crate::builder::{BuiltMesh3d, MeshBuilder3d, budget, gather};
use crate::{GeometryGenError, Invalid, Result};

/// Stable deterministic identifier for a slot registered on a [`MeshAssembly3d`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AssemblySlotId(pub u32);

impl AssemblySlotId {
    #[must_use]
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Metadata describing one material/shadow partition inside a [`MeshAssembly3d`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AssemblySlotDesc {
    pub name: String,
    pub cast_shadows: bool,
    pub receive_shadows: bool,
}

impl AssemblySlotDesc {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            cast_shadows: true,
            receive_shadows: true,
        }
    }

    #[must_use]
    pub const fn with_cast_shadows(mut self, enabled: bool) -> Self {
        self.cast_shadows = enabled;
        self
    }

    #[must_use]
    pub const fn with_receive_shadows(mut self, enabled: bool) -> Self {
        self.receive_shadows = enabled;
        self
    }
}

/// Named local-space attachment frame carried alongside an assembly.
#[derive(Debug, Clone, PartialEq)]
pub struct AssemblySocket3d {
    pub name: String,
    pub transform: Affine3A,
}

impl AssemblySocket3d {
    #[must_use]
    pub fn new(name: impl Into<String>, transform: Affine3A) -> Self {
        Self {
            name: name.into(),
            transform,
        }
    }
}

/// One compacted, self-contained mesh built for a non-empty assembly slot.
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltAssemblyPart {
    pub slot_id: AssemblySlotId,
    pub slot: AssemblySlotDesc,
    pub mesh: MeshAsset,
}

/// Immutable output of [`MeshAssembly3d::build_parts`].
///
/// Empty slots registered on the builder are omitted from `parts`, while non-empty slots retain
/// their original [`AssemblySlotId`] values in strictly ascending order.
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltAssembly3d {
    pub parts: Vec<BuiltAssemblyPart>,
    pub sockets: Vec<AssemblySocket3d>,
}

impl BuiltAssembly3d {
    #[must_use]
    pub fn parts(&self) -> &[BuiltAssemblyPart] {
        &self.parts
    }

    #[must_use]
    pub fn sockets(&self) -> &[AssemblySocket3d] {
        &self.sockets
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    #[must_use]
    pub fn part(&self, slot_id: AssemblySlotId) -> Option<&BuiltAssemblyPart> {
        self.parts.iter().find(|part| part.slot_id == slot_id)
    }

    #[must_use]
    pub fn part_by_name(&self, name: &str) -> Option<&BuiltAssemblyPart> {
        self.parts.iter().find(|part| part.slot.name == name)
    }

    #[must_use]
    pub fn socket(&self, name: &str) -> Option<&AssemblySocket3d> {
        self.sockets.iter().find(|socket| socket.name == name)
    }

    /// Returns the union AABB across all built parts, or `None` when empty.
    #[must_use]
    pub fn bounds(&self) -> Option<Aabb3d> {
        let mut iter = self.parts.iter().map(|part| part.mesh.bounds());
        let first = iter.next()?;
        Some(iter.fold(first, Aabb3d::union))
    }
}

#[derive(Debug, Clone)]
struct SlotEntry {
    id: AssemblySlotId,
    desc: AssemblySlotDesc,
    builder: MeshBuilder3d,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Counts {
    vertices: usize,
    indices: usize,
}

impl Counts {
    fn include(&mut self, part: &MeshBuilder3d) -> Result<()> {
        self.vertices = self.vertices.saturating_add(part.vertices.len());
        self.indices = self.indices.saturating_add(part.indices.len());
        budget(self.vertices, self.indices)
    }
}

/// Composes static triangle geometry into named material/shadow slots with optional sockets.
///
/// Reuses [`MeshBuilder3d`] invariants: static triangles only, finite invertible transforms
/// (negative-determinant mirrors flip winding and adjust normals/tangents), and deterministic
/// slot ordering across merges and compaction.
#[derive(Debug, Clone, Default)]
pub struct MeshAssembly3d {
    slots: Vec<SlotEntry>,
    slot_names: HashMap<String, AssemblySlotId>,
    sockets: Vec<AssemblySocket3d>,
    socket_names: HashMap<String, usize>,
    totals: Counts,
}

impl MeshAssembly3d {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a new uniquely named slot and assigns its stable [`AssemblySlotId`].
    pub fn add_slot(&mut self, desc: AssemblySlotDesc) -> Result<AssemblySlotId> {
        validate_name(&desc.name, "slot name must be non-empty")?;
        if self.slot_names.contains_key(&desc.name) {
            return Err(GeometryGenError::DuplicateSlotName(desc.name));
        }
        let raw = u32::try_from(self.slots.len()).map_err(|_| GeometryGenError::IndexLimit)?;
        let id = AssemblySlotId(raw);
        self.slots.try_reserve(1)?;
        self.slot_names.try_reserve(1)?;
        self.slot_names.insert(copy_name(&desc.name)?, id);
        self.slots.push(SlotEntry {
            id,
            desc,
            builder: MeshBuilder3d::new(),
        });
        Ok(id)
    }

    /// Reuses an existing slot with identical settings, or registers a new one.
    ///
    /// Returns [`GeometryGenError::DuplicateSlotName`] if a slot with the same name exists
    /// with conflicting shadow flags.
    pub fn ensure_slot(&mut self, desc: AssemblySlotDesc) -> Result<AssemblySlotId> {
        validate_name(&desc.name, "slot name must be non-empty")?;
        if let Some(&id) = self.slot_names.get(&desc.name) {
            let existing = &self.slots[id.0 as usize].desc;
            if existing == &desc {
                return Ok(id);
            }
            return Err(GeometryGenError::DuplicateSlotName(desc.name));
        }
        self.add_slot(desc)
    }

    #[must_use]
    pub fn slot_id(&self, name: &str) -> Option<AssemblySlotId> {
        self.slot_names.get(name).copied()
    }

    #[must_use]
    pub fn slot_desc(&self, id: AssemblySlotId) -> Option<&AssemblySlotDesc> {
        self.slots.get(id.0 as usize).map(|entry| &entry.desc)
    }

    pub fn slots(&self) -> impl Iterator<Item = (AssemblySlotId, &AssemblySlotDesc)> {
        self.slots.iter().map(|entry| (entry.id, &entry.desc))
    }

    /// Adds a uniquely named socket after validating that its transform is finite and invertible.
    pub fn add_socket(&mut self, socket: AssemblySocket3d) -> Result<&mut Self> {
        validate_name(&socket.name, "socket name must be non-empty")?;
        validate_affine(socket.transform)?;
        if self.socket_names.contains_key(&socket.name) {
            return Err(GeometryGenError::DuplicateSocketName(socket.name));
        }
        let index = self.sockets.len();
        self.sockets.try_reserve(1)?;
        self.socket_names.try_reserve(1)?;
        self.socket_names.insert(copy_name(&socket.name)?, index);
        self.sockets.push(socket);
        Ok(self)
    }

    #[must_use]
    pub fn sockets(&self) -> &[AssemblySocket3d] {
        &self.sockets
    }

    /// Returns `true` when no slot contains any triangles.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.totals.indices == 0
    }

    fn append_part(&mut self, index: usize, part: MeshBuilder3d) -> Result<&mut Self> {
        let mut totals = self.totals;
        totals.include(&part)?;
        let builder = &mut self.slots[index].builder;
        let streams = builder.reserve_append(&part)?;
        builder.append_reserved(part, streams);
        self.totals = totals;
        Ok(self)
    }

    /// Appends a procedural [`MeshBuilder3d`] into `slot` under `transform`.
    ///
    /// Negative-determinant transforms flip triangle winding and adjust normals/tangents.
    /// Fails atomically without mutating the assembly on invalid slots, degenerate triangles,
    /// or non-invertible transforms.
    pub fn add_builder(
        &mut self,
        slot: AssemblySlotId,
        builder: MeshBuilder3d,
        transform: Affine3A,
    ) -> Result<&mut Self> {
        let slot_index = self.checked_slot_index(slot)?;
        let transform = validate_affine(transform)?;
        self.append_compacted(slot_index, &builder, transform)
    }

    fn append_compacted(
        &mut self,
        slot_index: usize,
        builder: &MeshBuilder3d,
        transform: Mat4,
    ) -> Result<&mut Self> {
        let mut compacted = compact_builder(builder, &builder.indices, slot_index as u32)?;
        compacted.transform(transform)?;
        compacted.ensure_tangents()?;
        self.append_part(slot_index, compacted)
    }

    /// Appends all drawn triangles of a static `MeshAsset` into `slot` under `transform`.
    ///
    /// Rejects non-triangle topologies, skinned meshes, and morph targets.
    pub fn add_mesh(
        &mut self,
        slot: AssemblySlotId,
        mesh: &MeshAsset,
        transform: Affine3A,
    ) -> Result<&mut Self> {
        let index = self.checked_slot_index(slot)?;
        let transform = validate_affine(transform)?;
        self.append_compacted(index, &MeshBuilder3d::from_mesh(mesh)?, transform)
    }

    /// Splits a static multi-submesh `MeshAsset` into assembly slots using `slot_for_submesh`.
    ///
    /// Each submesh's vertices are compacted independently so every slot receives only its own
    /// referenced vertices. Fails atomically if any submesh maps to an unknown slot or fails
    /// geometry validation.
    pub fn add_mesh_by_submesh(
        &mut self,
        mesh: &MeshAsset,
        transform: Affine3A,
        mut slot_for_submesh: impl FnMut(usize) -> Result<AssemblySlotId>,
    ) -> Result<&mut Self> {
        validate_affine(transform)?;
        let imported = MeshBuilder3d::from_mesh(mesh)?;
        let submesh_count = mesh.draw_index_ranges().count();
        let mut target_slots = Vec::new();
        target_slots.try_reserve_exact(submesh_count)?;
        for ordinal in 0..submesh_count {
            let slot = slot_for_submesh(ordinal)?;
            let slot_index = self.checked_slot_index(slot)?;
            target_slots.push((slot_index, ordinal));
        }

        let mut partitions: Vec<Vec<u32>> = Vec::new();
        partitions.try_reserve_exact(submesh_count)?;
        partitions.resize_with(submesh_count, Vec::new);
        for (face_idx, &group) in imported.face_groups.iter().enumerate() {
            let tri = &imported.indices[face_idx * 3..face_idx * 3 + 3];
            let partition = &mut partitions[group as usize];
            partition.try_reserve(tri.len())?;
            partition.extend_from_slice(tri);
        }

        // Group touched slots without allocating tree nodes. The ordinal
        // preserves source order when several submeshes share a slot.
        target_slots.sort_unstable();
        let mut staged_parts = Vec::new();
        staged_parts.try_reserve_exact(submesh_count.min(self.slots.len()))?;
        let mut scratch = PartitionScratch::new(&imported)?;
        let mut totals = self.totals;
        for group in target_slots.chunk_by(|a, b| a.0 == b.0) {
            let slot_index = group[0].0;
            let mut builder = MeshBuilder3d::new();
            for &(_, ordinal) in group {
                let indices = &partitions[ordinal];
                if indices.is_empty() {
                    continue;
                }
                let mut compacted =
                    scratch.compact(&imported, indices, self.slots[slot_index].id.raw())?;
                compacted.transform(transform.into())?;
                compacted.ensure_tangents()?;
                totals.include(&compacted)?;
                let streams = builder.reserve_append(&compacted)?;
                builder.append_reserved(compacted, streams);
            }
            if !builder.indices.is_empty() {
                staged_parts.push((slot_index, builder));
            }
        }
        let mut reserved = Vec::new();
        reserved.try_reserve_exact(staged_parts.len())?;
        for (slot_index, part) in staged_parts {
            let streams = self.slots[slot_index].builder.reserve_append(&part)?;
            reserved.push((slot_index, part, streams));
        }
        for (slot_index, part, streams) in reserved {
            self.slots[slot_index]
                .builder
                .append_reserved(part, streams);
        }
        self.totals = totals;
        Ok(self)
    }

    /// Merges another assembly under `transform`, preserving `self`'s existing [`AssemblySlotId`]s.
    ///
    /// Merge policy (atomic on error):
    /// - Matching slot names with identical shadow settings merge into `self`'s existing slot ID.
    /// - Matching slot names with differing shadow settings return [`GeometryGenError::DuplicateSlotName`].
    /// - New slot names are appended in `other`'s deterministic slot order.
    /// - Duplicate socket names return [`GeometryGenError::DuplicateSocketName`].
    pub fn merge(&mut self, other: &Self, transform: Affine3A) -> Result<&mut Self> {
        validate_affine(transform)?;

        // Each source name is unique, so each destination is reserved once.
        // Keep new slots private until all transforms and allocations succeed.
        let mut totals = self.totals;
        let mut additions = Vec::new();
        let mut reserved = Vec::new();
        let mut sockets = Vec::new();
        sockets.try_reserve_exact(other.sockets.len())?;
        for socket in &other.sockets {
            if self.socket_names.contains_key(&socket.name) {
                return Err(GeometryGenError::DuplicateSocketName(copy_name(
                    &socket.name,
                )?));
            }
            let combined = transform * socket.transform;
            validate_affine(combined)?;
            sockets.push((
                copy_name(&socket.name)?,
                AssemblySocket3d::new(copy_name(&socket.name)?, combined),
            ));
        }
        for entry in &other.slots {
            let existing = self.slot_id(&entry.desc.name);
            let id = if let Some(id) = existing {
                if self.slots[id.0 as usize].desc != entry.desc {
                    return Err(GeometryGenError::DuplicateSlotName(copy_name(
                        &entry.desc.name,
                    )?));
                }
                id
            } else {
                let index = self
                    .slots
                    .len()
                    .checked_add(additions.len())
                    .ok_or(GeometryGenError::IndexLimit)?;
                AssemblySlotId(u32::try_from(index).map_err(|_| GeometryGenError::IndexLimit)?)
            };
            let mut part = MeshBuilder3d::new();
            if !entry.builder.indices.is_empty() {
                part = compact_builder(&entry.builder, &entry.builder.indices, id.raw())?;
                part.transform(transform.into())?;
                part.ensure_tangents()?;
                totals.include(&part)?;
            }
            if existing.is_some() {
                let index = id.0 as usize;
                let streams = self.slots[index].builder.reserve_append(&part)?;
                reserved.try_reserve(1)?;
                reserved.push((index, part, streams));
            } else {
                additions.try_reserve(1)?;
                additions.push((
                    copy_name(&entry.desc.name)?,
                    SlotEntry {
                        id,
                        desc: AssemblySlotDesc {
                            name: copy_name(&entry.desc.name)?,
                            ..entry.desc
                        },
                        builder: part,
                    },
                ));
            }
        }
        self.slots.try_reserve(additions.len())?;
        self.slot_names.try_reserve(additions.len())?;
        self.sockets.try_reserve(sockets.len())?;
        self.socket_names.try_reserve(sockets.len())?;

        // Commit only moves and writes to reserved storage.
        for (index, part, streams) in reserved {
            self.slots[index].builder.append_reserved(part, streams);
        }
        for (name, entry) in additions {
            self.slot_names.insert(name, entry.id);
            self.slots.push(entry);
        }
        for (name, socket) in sockets {
            self.socket_names.insert(name, self.sockets.len());
            self.sockets.push(socket);
        }
        self.totals = totals;
        Ok(self)
    }

    /// Builds one vertex-compacted [`BuiltAssemblyPart`] per non-empty slot in ascending slot ID order.
    ///
    /// Empty slots are omitted while non-empty slots retain their registered [`AssemblySlotId`].
    /// Returns [`GeometryGenError::EmptyAssembly`] when no slot contains geometry.
    pub fn build_parts(&self) -> Result<BuiltAssembly3d> {
        let mut parts = Vec::new();
        for entry in &self.slots {
            if entry.builder.indices.is_empty() {
                continue;
            }
            let mut compacted = compact_builder(&entry.builder, &entry.builder.indices, 0)?;
            compacted.ensure_tangents()?;
            let built = compacted.build_with_material_groups()?;
            parts.push(BuiltAssemblyPart {
                slot_id: entry.id,
                slot: entry.desc.clone(),
                mesh: built.mesh,
            });
        }
        if parts.is_empty() {
            return Err(GeometryGenError::EmptyAssembly);
        }
        Ok(BuiltAssembly3d {
            parts,
            sockets: self.sockets.clone(),
        })
    }

    /// Builds a single combined [`BuiltMesh3d`] whose submeshes and `material_groups` follow
    /// ascending non-empty [`AssemblySlotId`] order, geometrically equivalent to [`Self::build_parts`].
    pub fn build_combined(&self) -> Result<BuiltMesh3d> {
        let mut combined = MeshBuilder3d::new();
        let mut non_empty = false;
        for entry in &self.slots {
            if entry.builder.indices.is_empty() {
                continue;
            }
            non_empty = true;
            let mut compacted =
                compact_builder(&entry.builder, &entry.builder.indices, entry.id.raw())?;
            compacted.ensure_tangents()?;
            combined.merge(compacted, Affine3A::IDENTITY)?;
        }
        if !non_empty {
            return Err(GeometryGenError::EmptyAssembly);
        }
        combined.build_with_material_groups()
    }

    fn checked_slot_index(&self, slot: AssemblySlotId) -> Result<usize> {
        let index = slot.0 as usize;
        if index >= self.slots.len() {
            return Err(GeometryGenError::UnknownSlot(slot.0));
        }
        Ok(index)
    }
}

/// Exports a [`BuiltAssembly3d`] to binary glTF 2.0 (`.glb`) via [`export_scene_to_glb`].
///
/// Mapping contract:
/// - Each [`BuiltAssemblyPart`] becomes one glTF node and mesh named after `part.slot.name`,
///   using the [`GlbExportMaterial`] supplied by `material_for_part`.
/// - Static mesh attributes (`POSITION`, `NORMAL`, `TANGENT`, `TEXCOORD_0`, `TEXCOORD_1`,
///   `COLOR_0`) and metallic-roughness PBR materials are preserved in standard glTF 2.0 space.
/// - Engine-side [`AssemblySocket3d`] attachment transforms and Nara shadow flags
///   (`cast_shadows`, `receive_shadows`) are not encoded in the glTF 2.0 export.
pub fn export_assembly_to_glb<'a>(
    assembly: &'a BuiltAssembly3d,
    mut material_for_part: impl FnMut(&'a BuiltAssemblyPart) -> GlbExportMaterial<'a>,
) -> Result<Vec<u8>> {
    let meshes: Vec<GlbExportMesh<'a>> = assembly
        .parts
        .iter()
        .map(|part| GlbExportMesh {
            name: part.slot.name.as_str(),
            mesh: &part.mesh,
            material: material_for_part(part),
        })
        .collect();
    Ok(export_scene_to_glb(&meshes)?)
}

/// Exports a [`BuiltAssembly3d`] to `.glb` using default metallic-roughness materials named
/// after each part's slot name.
pub fn export_assembly_to_glb_default(assembly: &BuiltAssembly3d) -> Result<Vec<u8>> {
    export_assembly_to_glb(assembly, |part| GlbExportMaterial {
        name: part.slot.name.as_str(),
        ..GlbExportMaterial::default()
    })
}

fn copy_name(name: &str) -> Result<String> {
    let mut copy = String::new();
    copy.try_reserve_exact(name.len())?;
    copy.push_str(name);
    Ok(copy)
}

fn validate_name(name: &str, message: &'static str) -> Result<()> {
    if name.trim().is_empty() {
        return Err(Invalid(message));
    }
    Ok(())
}

fn validate_affine(transform: Affine3A) -> Result<Mat4> {
    let matrix: Mat4 = transform.into();
    crate::triangle::checked_affine_determinant(&matrix)
        .ok_or(Invalid("expected an invertible finite affine transform"))?;
    Ok(matrix)
}

struct PartitionScratch {
    generation: u32,
    remap: Vec<(u32, u32)>,
    adjacent: std::collections::HashMap<u32, Vec<u32>>,
}
fn compact_builder(
    source: &MeshBuilder3d,
    indices: &[u32],
    group_id: u32,
) -> Result<MeshBuilder3d> {
    PartitionScratch::new(source)?.compact(source, indices, group_id)
}
impl PartitionScratch {
    fn new(source: &MeshBuilder3d) -> Result<Self> {
        let mut remap = Vec::new();
        remap.try_reserve_exact(source.vertices.len())?;
        remap.resize(source.vertices.len(), (0, 0));
        let mut adjacent = std::collections::HashMap::<_, Vec<_>>::new();
        for &(a, b) in &source.seams {
            adjacent.try_reserve(1)?;
            let neighbors = adjacent.entry(a).or_default();
            neighbors.try_reserve(1)?;
            neighbors.push(b);
        }
        Ok(Self {
            generation: 0,
            remap,
            adjacent,
        })
    }
    fn compact(
        &mut self,
        source: &MeshBuilder3d,
        indices: &[u32],
        group_id: u32,
    ) -> Result<MeshBuilder3d> {
        if indices.is_empty() || !indices.len().is_multiple_of(3) {
            return Err(GeometryGenError::UnsupportedMesh);
        }
        crate::builder::validate_triangles(&source.vertices, indices)?;

        self.generation += 1;
        let generation = self.generation;
        let remap = &mut self.remap;
        let mut kept = Vec::new();
        let mut new_indices = Vec::new();
        new_indices.try_reserve_exact(indices.len())?;
        for &old in indices {
            let mapped = &mut remap[old as usize];
            if mapped.0 != generation {
                kept.try_reserve(1)?;
                *mapped = (generation, kept.len() as u32);
                kept.push(old);
            }
            new_indices.push(mapped.1);
        }
        budget(kept.len(), new_indices.len())?;

        let mut vertices = Vec::new();
        vertices.try_reserve_exact(kept.len())?;
        for &old in &kept {
            vertices.push(source.vertices[old as usize]);
        }
        let uv1 = gather(&source.uv1, &kept)?;
        let aux = gather(&source.aux, &kept)?;
        let tangents = gather(&source.tangents, &kept)?;
        let mut seams = Vec::new();
        for &a in &kept {
            for &b in self.adjacent.get(&a).into_iter().flatten() {
                let (stamp, j) = remap[b as usize];
                if stamp == generation {
                    seams.try_reserve(1)?;
                    seams.push((remap[a as usize].1, j));
                }
            }
        }
        let mut face_groups = Vec::new();
        face_groups.try_reserve_exact(new_indices.len() / 3)?;
        face_groups.resize(new_indices.len() / 3, group_id);

        Ok(MeshBuilder3d {
            vertices,
            indices: new_indices,
            face_groups,
            uv1,
            aux,
            tangents,
            seams,
        })
    }
}

#[test]
fn late_merge_capacity_failure_keeps_slots_sockets_and_counts() {
    let mut base = MeshAssembly3d::new();
    let mut other = MeshAssembly3d::new();
    let quad = crate::quad(nara_core::Vec2::ONE).unwrap();
    let id = base.add_slot(AssemblySlotDesc::new("existing")).unwrap();
    base.add_mesh(id, &quad, Affine3A::IDENTITY).unwrap();
    base.add_mesh_by_submesh(&quad, Affine3A::IDENTITY, |_| Ok(id))
        .unwrap();
    assert_eq!(
        base.totals,
        Counts {
            vertices: 8,
            indices: 12
        }
    );
    for name in ["existing", "new"] {
        let slot = other.add_slot(AssemblySlotDesc::new(name)).unwrap();
        other.add_mesh(slot, &quad, Affine3A::IDENTITY).unwrap();
    }
    other
        .add_socket(AssemblySocket3d::new("extra", Affine3A::IDENTITY))
        .unwrap();
    let before = base.build_parts().unwrap();
    let initial = base.totals;
    // Simulate the last available quad without allocating a million vertices.
    for counts in [
        Counts {
            vertices: crate::MAX_VERTICES - 4,
            ..initial
        },
        Counts {
            indices: crate::MAX_INDICES - 6,
            ..initial
        },
    ] {
        base.totals = counts;
        assert!(matches!(
            base.merge(&other, Affine3A::IDENTITY),
            Err(GeometryGenError::Capacity("runtime mesh"))
        ));
        assert_eq!(base.totals, counts);
        assert_eq!(base.build_parts().unwrap(), before);
        assert_eq!(base.slot_id("new"), None);
        assert!(base.socket_names.is_empty());
    }
    base.totals = initial;
    base.merge(&other, Affine3A::IDENTITY).unwrap();
    assert_eq!(
        base.totals,
        Counts {
            vertices: 16,
            indices: 24
        }
    );
}

#[test]
fn late_submesh_capacity_failure_keeps_prepopulated_slots() {
    let mut source = MeshAssembly3d::new();
    let quad = crate::quad(nara_core::Vec2::ONE).unwrap();
    for name in ["left", "right", "top"] {
        let id = source.add_slot(AssemblySlotDesc::new(name)).unwrap();
        source.add_mesh(id, &quad, Affine3A::IDENTITY).unwrap();
    }
    let mesh = source.build_combined().unwrap().mesh;
    let mut target = MeshAssembly3d::new();
    let [first, _, last] = ["first", "empty", "last"]
        .map(|name| target.add_slot(AssemblySlotDesc::new(name)).unwrap());
    target.add_mesh(last, &quad, Affine3A::IDENTITY).unwrap();
    let before = target.build_parts().unwrap();
    target.totals.vertices = crate::MAX_VERTICES - 8;
    let counts = target.totals;
    assert!(matches!(
        target.add_mesh_by_submesh(&mesh, Affine3A::IDENTITY, |i| Ok([last, first, last][i])),
        Err(GeometryGenError::Capacity("runtime mesh"))
    ));
    assert_eq!(target.totals, counts);
    assert_eq!(target.build_parts().unwrap(), before);
}
