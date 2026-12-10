use std::collections::BTreeMap;

use nara_asset::model::{MeshMorphTarget, MorphDelta3d};
use nara_core::Vec3;

pub(super) struct OwnedMorphs(Vec<[Option<EditableDelta>; 3]>);

enum EditableDelta {
    Dense(Vec<Vec3>),
    Sparse(BTreeMap<u32, Vec3>),
}

impl OwnedMorphs {
    pub(super) fn from_targets(targets: &[MeshMorphTarget]) -> Self {
        Self(
            targets
                .iter()
                .map(|target| {
                    streams(target).map(|stream| {
                        stream.as_ref().map(|delta| match delta {
                            MorphDelta3d::Dense(values) => EditableDelta::Dense(values.clone()),
                            MorphDelta3d::Sparse { indices, values } => EditableDelta::Sparse(
                                indices
                                    .iter()
                                    .copied()
                                    .zip(values.iter().copied())
                                    .collect(),
                            ),
                        })
                    })
                })
                .collect(),
        )
    }

    pub(super) fn interpolate(&mut self, first: usize, second: usize, t: f64) {
        let lerp = |a: Vec3, b: Vec3| a.as_dvec3().lerp(b.as_dvec3(), t).as_vec3();
        for delta in self.0.iter_mut().flatten().flatten() {
            match delta {
                EditableDelta::Dense(values) => {
                    let merged = lerp(values[first], values[second]);
                    values[first] = merged;
                }
                EditableDelta::Sparse(values) => {
                    let keep = values.remove(&(first as u32));
                    let drop = values.remove(&(second as u32));
                    if keep.is_some() || drop.is_some() {
                        let merged = lerp(keep.unwrap_or_default(), drop.unwrap_or_default());
                        if merged != Vec3::ZERO {
                            values.insert(first as u32, merged);
                        }
                    }
                }
            }
        }
    }

    pub(super) fn into_targets(self) -> Vec<MeshMorphTarget> {
        self.0
            .into_iter()
            .map(|target| {
                let [positions, normals, tangents] = target.map(|stream| {
                    stream.map(|delta| match delta {
                        EditableDelta::Dense(values) => MorphDelta3d::Dense(values),
                        EditableDelta::Sparse(entries) => {
                            let (indices, values) = entries.into_iter().unzip();
                            MorphDelta3d::Sparse { indices, values }
                        }
                    })
                });
                MeshMorphTarget {
                    positions,
                    normals,
                    tangents,
                }
            })
            .collect()
    }
}

pub(super) fn streams(target: &MeshMorphTarget) -> [&Option<MorphDelta3d>; 3] {
    [&target.positions, &target.normals, &target.tangents]
}
