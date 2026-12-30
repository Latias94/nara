//! Multi-slot pure-CPU 3D mesh assembly, compaction, sockets, and GLB export.

use std::collections::BTreeMap;

use glam::DVec3;
use nara_asset_formats::model::{GlbExportMaterial, GlbExportMesh, MeshAsset, export_scene_to_glb};
use nara_core::{Aabb3d, Affine3A, Mat4, Vec4};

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

/// Composes static triangle geometry into named material/shadow slots with optional sockets.
///
/// Reuses [`MeshBuilder3d`] invariants: static triangles only, finite invertible transforms
/// (negative-determinant mirrors flip winding and adjust normals/tangents), and deterministic
/// slot ordering across merges and compaction.
#[derive(Debug, Clone, Default)]
pub struct MeshAssembly3d {
    slots: Vec<SlotEntry>,
    slot_names: BTreeMap<String, AssemblySlotId>,
    sockets: Vec<AssemblySocket3d>,
    socket_names: BTreeMap<String, usize>,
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
        self.slot_names.insert(desc.name.clone(), id);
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
        self.socket_names.insert(socket.name.clone(), index);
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
        self.slots
            .iter()
            .all(|entry| entry.builder.indices.is_empty())
    }

    fn total_counts(&self) -> (usize, usize) {
        self.slots.iter().fold((0usize, 0usize), |(v, i), entry| {
            (
                v.saturating_add(entry.builder.vertices.len()),
                i.saturating_add(entry.builder.indices.len()),
            )
        })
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
        validate_affine(transform)?;
        let mut compacted = compact_builder(&builder, &builder.indices, slot.raw())?;
        compacted.transform(transform.into())?;
        compacted.ensure_tangents()?;
        let (total_v, total_i) = self.total_counts();
        budget(
            total_v.saturating_add(compacted.vertices.len()),
            total_i.saturating_add(compacted.indices.len()),
        )?;
        self.slots[slot_index]
            .builder
            .merge(compacted, Affine3A::IDENTITY)?;
        Ok(self)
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
        let slot_index = self.checked_slot_index(slot)?;
        validate_affine(transform)?;
        let mut staged = MeshBuilder3d::new();
        staged.add_mesh(mesh, transform, slot.raw())?;
        let compacted = compact_builder(&staged, &staged.indices, slot.raw())?;
        let (total_v, total_i) = self.total_counts();
        budget(
            total_v.saturating_add(compacted.vertices.len()),
            total_i.saturating_add(compacted.indices.len()),
        )?;
        self.slots[slot_index]
            .builder
            .merge(compacted, Affine3A::IDENTITY)?;
        Ok(self)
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
            target_slots.push((slot, slot_index));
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

        let mut staged_parts = Vec::new();
        staged_parts.try_reserve_exact(self.slots.len())?;
        staged_parts.resize_with(self.slots.len(), || None);
        let mut scratch = PartitionScratch::new(&imported)?;
        let (mut total_v, mut total_i) = self.total_counts();
        for ((slot, slot_index), indices) in target_slots.into_iter().zip(partitions) {
            if indices.is_empty() {
                continue;
            }
            let mut compacted = scratch.compact(&imported, &indices, slot.raw())?;
            compacted.transform(transform.into())?;
            compacted.ensure_tangents()?;
            total_v = total_v.saturating_add(compacted.vertices.len());
            total_i = total_i.saturating_add(compacted.indices.len());
            budget(total_v, total_i)?;
            let builder = staged_parts[slot_index].get_or_insert_with(MeshBuilder3d::new);
            builder.merge(compacted, Affine3A::IDENTITY)?;
        }
        let mut reserved = Vec::new();
        reserved.try_reserve_exact(submesh_count.min(self.slots.len()))?;
        for (slot_index, part) in staged_parts.into_iter().enumerate() {
            if let Some(part) = part {
                let streams = self.slots[slot_index].builder.reserve_append(&part)?;
                reserved.push((slot_index, part, streams));
            }
        }
        for (slot_index, part, streams) in reserved {
            self.slots[slot_index]
                .builder
                .append_reserved(part, streams);
        }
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

        // Phase 1: Validate all slot and socket conflicts without mutating `self`.
        let mut new_slots: Vec<AssemblySlotDesc> = Vec::new();
        let mut slot_mapping: Vec<(usize, AssemblySlotId)> = Vec::with_capacity(other.slots.len());
        let mut next_slot_raw = self.slots.len();
        for entry in &other.slots {
            if let Some(&existing_id) = self.slot_names.get(&entry.desc.name) {
                if self.slots[existing_id.0 as usize].desc != entry.desc {
                    return Err(GeometryGenError::DuplicateSlotName(entry.desc.name.clone()));
                }
                slot_mapping.push((existing_id.0 as usize, existing_id));
            } else {
                let raw = u32::try_from(next_slot_raw).map_err(|_| GeometryGenError::IndexLimit)?;
                let id = AssemblySlotId(raw);
                next_slot_raw += 1;
                new_slots.push(entry.desc.clone());
                slot_mapping.push((raw as usize, id));
            }
        }

        let mut transformed_sockets = Vec::with_capacity(other.sockets.len());
        for socket in &other.sockets {
            if self.socket_names.contains_key(&socket.name) {
                return Err(GeometryGenError::DuplicateSocketName(socket.name.clone()));
            }
            let combined = transform * socket.transform;
            validate_affine(combined)?;
            transformed_sockets.push(AssemblySocket3d {
                name: socket.name.clone(),
                transform: combined,
            });
        }

        // Phase 2: Stage transformed geometry and check total vertex/index budgets.
        let (mut total_v, mut total_i) = self.total_counts();
        let mut staged_geometry: Vec<(usize, MeshBuilder3d)> = Vec::new();
        for (entry, &(target_index, target_id)) in other.slots.iter().zip(&slot_mapping) {
            if entry.builder.indices.is_empty() {
                continue;
            }
            let mut part =
                compact_builder(&entry.builder, &entry.builder.indices, target_id.raw())?;
            part.transform(transform.into())?;
            part.ensure_tangents()?;
            total_v = total_v.saturating_add(part.vertices.len());
            total_i = total_i.saturating_add(part.indices.len());
            budget(total_v, total_i)?;
            staged_geometry.push((target_index, part));
        }

        // Phase 3: Commit validated slots, geometry, and sockets.
        for desc in new_slots {
            let id = AssemblySlotId(self.slots.len() as u32);
            self.slot_names.insert(desc.name.clone(), id);
            self.slots.push(SlotEntry {
                id,
                desc,
                builder: MeshBuilder3d::new(),
            });
        }
        for (target_index, part) in staged_geometry {
            self.slots[target_index]
                .builder
                .merge(part, Affine3A::IDENTITY)?;
        }
        for socket in transformed_sockets {
            let index = self.sockets.len();
            self.socket_names.insert(socket.name.clone(), index);
            self.sockets.push(socket);
        }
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

fn validate_name(name: &str, message: &'static str) -> Result<()> {
    if name.trim().is_empty() {
        return Err(Invalid(message));
    }
    Ok(())
}

fn validate_affine(transform: Affine3A) -> Result<Mat4> {
    let matrix: Mat4 = transform.into();
    let wide = matrix.as_dmat4();
    let det = wide.determinant();
    if !matrix.is_finite() || matrix.row(3) != Vec4::W || !det.is_finite() || det == 0.0 {
        return Err(Invalid("expected an invertible finite affine transform"));
    }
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
        for (tri_idx, tri) in indices.as_chunks::<3>().0.iter().enumerate() {
            let [a, b, c] = *tri;
            let va = source
                .vertices
                .get(a as usize)
                .ok_or(Invalid("index out of bounds"))?;
            let vb = source
                .vertices
                .get(b as usize)
                .ok_or(Invalid("index out of bounds"))?;
            let vc = source
                .vertices
                .get(c as usize)
                .ok_or(Invalid("index out of bounds"))?;
            let cross = (vb.position.as_dvec3() - va.position.as_dvec3())
                .cross(vc.position.as_dvec3() - va.position.as_dvec3());
            if !cross.is_finite() || cross == DVec3::ZERO {
                return Err(GeometryGenError::DegenerateTriangle(tri_idx));
            }
        }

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
