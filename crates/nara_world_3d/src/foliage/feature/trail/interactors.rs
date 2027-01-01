use super::*;

pub(super) struct RankedInteractor {
    dist_sq: f64,
    entity: Entity,
    row: TrailInteractor,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect_trail_interactors(
    samples: &[(WorldInteractorSample, bool)],
    field: crate::foliage::feature::ResolvedField<'_>,
    view_layers: RenderLayers,
    world_origin_offset: [f64; 3],
    field_exempt: bool,
    origin_world_xz: [f64; 2],
    extent_m: f32,
    world_eye: [f64; 3],
    trail_ref_y: f64,
    ranked: &mut Vec<RankedInteractor>,
    output: &mut Vec<TrailInteractor>,
) -> WorldBudgetCount3d {
    ranked.clear();
    let extent_f64 = f64::from(extent_m);
    let field_offset = if field_exempt {
        [0.0; 3]
    } else {
        world_origin_offset
    };

    for &(sample, exempt) in samples {
        if !sample.eligible(crate::foliage::feature::interaction_layers(
            view_layers,
            field.layers,
        )) {
            continue;
        }
        let row = sample.row;
        let center_local = Vec3::from_slice(&row.position_radius);
        let radius = row.position_radius[3].max(0.0);
        let axis = Vec3::from_slice(&row.axis_half_height);
        let half_height = row.axis_half_height[3].max(0.0);
        let falloff = row.params[0].max(0.0);
        let strength = row.velocity_strength[3].clamp(0.0, 1.0);
        if !center_local.is_finite()
            || !axis.is_finite()
            || !radius.is_finite()
            || !half_height.is_finite()
            || !falloff.is_finite()
            || strength <= 0.0
        {
            continue;
        }

        let offset = if exempt {
            [0.0; 3]
        } else {
            world_origin_offset
        };
        let abs_x = f64::from(center_local.x) + offset[0];
        let abs_z = f64::from(center_local.z) + offset[2];
        let horiz_reach =
            f64::from(radius + falloff + Vec2::new(axis.x, axis.z).length() * half_height);
        let rel_x = abs_x - origin_world_xz[0];
        let rel_z = abs_z - origin_world_xz[1];
        if rel_x + horiz_reach < 0.0
            || rel_x - horiz_reach > extent_f64
            || rel_z + horiz_reach < 0.0
            || rel_z - horiz_reach > extent_f64
        {
            continue;
        }

        // Filter against this field's XZ footprint and exact surface height + max blade height
        // so elevated bridges/flyers never crush grass.
        // Keep same-domain contacts local to avoid precision loss at large world offsets.
        let center_in_field = if exempt == field_exempt {
            center_local
        } else {
            Vec3::new(
                (abs_x - field_offset[0]) as f32,
                (f64::from(center_local.y) + offset[1] - field_offset[1]) as f32,
                (abs_z - field_offset[2]) as f32,
            )
        };
        let Some((vertical_weight, ground_scene_y)) =
            field_vertical_contact(field, center_in_field, axis, half_height, radius, falloff)
        else {
            continue;
        };
        if vertical_weight <= 0.0 {
            continue;
        }

        let ground_abs_y = f64::from(ground_scene_y) + field_offset[1];
        let dx = abs_x - world_eye[0];
        let dz = abs_z - world_eye[2];
        ranked.push(RankedInteractor {
            dist_sq: dx * dx + dz * dz,
            entity: sample.entity,
            row: TrailInteractor {
                pos_radius: [
                    rel_x as f32,
                    (ground_abs_y - trail_ref_y) as f32,
                    rel_z as f32,
                    radius,
                ],
                axis_half_height: [axis.x, axis.y, axis.z, half_height],
                motion_strength: [
                    row.velocity_strength[0],
                    row.velocity_strength[2],
                    strength * vertical_weight,
                    falloff.max(1.0e-4),
                ],
            },
        });
    }

    let submitted = ranked.len();
    let cmp = |a: &RankedInteractor, b: &RankedInteractor| {
        a.dist_sq
            .total_cmp(&b.dist_sq)
            .then_with(|| a.entity.cmp(&b.entity))
    };
    if submitted > MAX_TRAIL_INTERACTORS {
        ranked.select_nth_unstable_by(MAX_TRAIL_INTERACTORS, cmp);
        ranked.truncate(MAX_TRAIL_INTERACTORS);
    }
    ranked.sort_unstable_by(cmp);
    let applied = ranked.len();
    output.extend(ranked.drain(..).map(|entry| entry.row));
    WorldBudgetCount3d::new(submitted, applied)
}

pub(super) fn field_vertical_contact(
    field: crate::foliage::feature::ResolvedField<'_>,
    center: Vec3,
    axis: Vec3,
    half_height: f32,
    radius: f32,
    falloff: f32,
) -> Option<(f32, f32)> {
    let heightfield: &Heightfield3dAsset = field
        .terrain
        .map_or(&field.surface.component.heightfield, |clipmap| {
            &clipmap.heightfield
        });
    let half_size = heightfield.size() * 0.5;
    let settings = &field.surface.component.settings;
    let env = foliage_envelope(settings);
    let min_h = finite(settings.blade_height_min, 0.38).clamp(0.01, 64.0);
    let max_blade_height =
        finite(settings.blade_height_max, 0.85).clamp(min_h, 64.0) * env.max_height_mul;

    let reach = radius + falloff + half_height;
    let local_mat = Mat3::from(field.surface.local_from_world.matrix3);
    let local_reach_x = local_mat.row(0).length() * reach;
    let local_reach_z = local_mat.row(2).length() * reach;
    let local_center = field.surface.local_from_world.transform_point3(center);
    if local_center.x.abs() > half_size.x + local_reach_x
        || local_center.z.abs() > half_size.y + local_reach_z
    {
        return None;
    }

    // Sample center and capsule endpoints clamped into the heightfield footprint so tilted
    // capsules overlapping the field edge still find their closest surface height.
    let probe_points = if half_height > 1.0e-4 {
        [
            center,
            center - axis * half_height,
            center + axis * half_height,
        ]
    } else {
        [center, center, center]
    };

    let capsule_bottom = center.y - axis.y.abs() * half_height - radius;
    let capsule_top = center.y + axis.y.abs() * half_height + radius;
    let mut best: Option<(f32, f32)> = None;
    let probe_count = if half_height > 1.0e-4 { 3 } else { 1 };
    for &probe in &probe_points[..probe_count] {
        let lp = field.surface.local_from_world.transform_point3(probe);
        let cx = lp.x.clamp(-half_size.x, half_size.x);
        let cz = lp.z.clamp(-half_size.y, half_size.y);
        let Some(local_y) = heightfield.sample_height(cx, cz) else {
            continue;
        };
        let world_ground = field
            .surface
            .world_from_local
            .transform_point3(Vec3::new(cx, local_y, cz));
        let ground_y = world_ground.y;
        let blade_top_y = ground_y + max_blade_height;
        let weight =
            vertical_contact_weight(capsule_bottom, capsule_top, ground_y, blade_top_y, falloff);
        if weight > best.map_or(0.0, |(w, _)| w) {
            best = Some((weight, ground_y));
        }
    }
    best
}

pub(in crate::foliage::feature) fn vertical_contact_weight(
    capsule_bottom: f32,
    capsule_top: f32,
    ground_y: f32,
    blade_top_y: f32,
    falloff: f32,
) -> f32 {
    let gap = if capsule_bottom > blade_top_y {
        capsule_bottom - blade_top_y
    } else if capsule_top < ground_y {
        ground_y - capsule_top
    } else {
        0.0
    };
    if gap <= 0.0 {
        return 1.0;
    }
    let f = falloff.max(1.0e-4);
    if gap >= f {
        return 0.0;
    }
    let t = (gap / f).clamp(0.0, 1.0);
    1.0 - t * t * (3.0 - 2.0 * t)
}
