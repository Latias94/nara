use super::*;
use nara_asset::{AssetProductRef, vfx::*};
use nara_pbr_shader::shader_graph::deserialize_graph_map;
use serde::Deserialize;

/// Parameter expressions read defaults once during Cook. NVFX v1 never re-evaluates
/// them on override. Only Float declarations named `spawn_rate` or `<emitter>.spawn_rate`
/// drive runtime rates, with the emitter-specific value taking priority over the global
/// value and both taking priority over the baked spawn rate.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VfxGraphDocument {
    schema: u32,
    #[serde(default)]
    simulation: VfxSimulationPolicy3d,
    #[serde(default, deserialize_with = "declared_budget")]
    budget: Option<Budget>,
    #[serde(default)]
    #[serde(deserialize_with = "deserialize_graph_map")]
    parameters: BTreeMap<String, VfxParameterValue3d>,
    #[serde(default)]
    subgraphs: BTreeSet<String>,
    #[serde(deserialize_with = "deserialize_graph_map")]
    emitters: BTreeMap<String, VfxEmitterNode>,
}
impl Document for VfxGraphDocument {
    fn children(&self) -> &BTreeSet<String> {
        &self.subgraphs
    }
    fn schema(&self) -> u32 {
        self.schema
    }
}
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Budget {
    max_particles: u32,
    events_per_tick: u32,
    max_event_depth: u32,
    max_sub_emitter_rules: u32,
    trail_samples: u32,
}
// Preserve the original RON syntax budget:(...) while distinguishing omission.
fn declared_budget<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Budget>, D::Error> {
    Budget::deserialize(d).map(Some)
}
impl Default for Budget {
    fn default() -> Self {
        let max = VfxEffectBudgets3d::MAX;
        Self {
            max_particles: max.max_particles,
            events_per_tick: max.events_per_tick,
            max_event_depth: max.max_event_depth,
            max_sub_emitter_rules: max.max_sub_emitter_rules,
            trail_samples: max.trail_samples,
        }
    }
}
impl Budget {
    fn limits(&self) -> VfxEffectBudgets3d {
        VfxEffectBudgets3d {
            max_particles: self.max_particles,
            events_per_tick: self.events_per_tick,
            max_event_depth: self.max_event_depth,
            max_sub_emitter_rules: self.max_sub_emitter_rules,
            trail_samples: self.trail_samples,
        }
    }
}
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct VfxEmitterNode {
    spawn: Spawn,
    initialize: Initialize,
    update: Update,
    events: Vec<Event>,
    outputs: Outputs,
    #[serde(deserialize_with = "deserialize_graph_map")]
    expressions: BTreeMap<u32, Expression>,
}
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Spawn {
    capacity: u32,
    rate: f32,
    bursts: Vec<Burst>,
    rate_expression: Option<u32>,
}
impl Default for Spawn {
    fn default() -> Self {
        let e = VfxEmitterDef3d::default();
        Self {
            capacity: e.capacity,
            rate: e.spawn_rate,
            bursts: vec![],
            rate_expression: None,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Burst {
    time: f32,
    count: u32,
}
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Initialize {
    shape: VfxShape3d,
    shape_extents: [f32; 3],
    lifetime: [f32; 2],
    speed: [f32; 2],
}
impl Default for Initialize {
    fn default() -> Self {
        let e = VfxEmitterDef3d::default();
        Self {
            shape: e.shape,
            shape_extents: e.shape_extents,
            lifetime: e.lifetime,
            speed: e.speed,
        }
    }
}
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Update {
    gravity: [f32; 3],
    wind: [f32; 3],
    drag: f32,
    collision: Collision,
    force_expression: Option<u32>,
}
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Collision {
    depth: bool,
    terrain: bool,
    analytical: bool,
    radius: f32,
    restitution: f32,
    friction: f32,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    trigger: VfxSubEmitterTrigger3d,
    target: String,
    spawn_count: u32,
    #[serde(default)]
    cooldown: f32,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trail {
    max_trails: u32,
    samples_per_trail: u32,
    lifetime: f32,
    width: f32,
}
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Outputs {
    renderer: VfxRendererKind3d,
    atlas_grid: [u32; 2],
    blend: VfxBlend3d,
    lit: bool,
    soft_depth: f32,
    trail: Option<Trail>,
    texture: Option<AssetProductRef>,
    mesh: Option<AssetProductRef>,
    shader: Option<AssetProductRef>,
}
impl Default for Outputs {
    fn default() -> Self {
        Self {
            renderer: Default::default(),
            atlas_grid: [1, 1],
            blend: Default::default(),
            lit: false,
            soft_depth: 0.,
            trail: None,
            texture: None,
            mesh: None,
            shader: None,
        }
    }
}

/// Expressions are evaluated offline. NVFX v1 stores only the resulting scalar or force.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
enum Expression {
    Float(f32),
    Vec3([f32; 3]),
    Parameter(String),
    Curve { input: u32, points: Vec<[f32; 2]> },
    Scale { force: u32, factor: u32 },
    Add(u32, u32),
}
#[derive(Clone, Copy)]
enum Value {
    Float(f32),
    Vec3([f32; 3]),
}
impl VfxEmitterNode {
    fn evaluate(
        &mut self,
        params: &BTreeMap<String, VfxParameterValue3d>,
    ) -> std::result::Result<(), String> {
        if self.expressions.len() > 256 {
            return Err("too many expression nodes".into());
        }
        let mut values = BTreeMap::new();
        while values.len() < self.expressions.len() {
            let before = values.len();
            for (&id, op) in &self.expressions {
                if values.contains_key(&id) {
                    continue;
                }
                let scalar = |key: &u32| match values.get(key) {
                    Some(Value::Float(v)) => Some(*v),
                    _ => None,
                };
                let vector = |key: &u32| match values.get(key) {
                    Some(Value::Vec3(v)) => Some(*v),
                    _ => None,
                };
                let value = match op {
                    Expression::Float(v) => Value::Float(*v),
                    Expression::Vec3(v) => Value::Vec3(*v),
                    Expression::Parameter(name) => match params.get(name) {
                        Some(VfxParameterValue3d::Float { value }) => Value::Float(*value),
                        Some(VfxParameterValue3d::Vec3 { value }) => Value::Vec3(value.to_array()),
                        None => return Err(format!("unknown parameter {name} at expression {id}")),
                        Some(_) => {
                            return Err(format!(
                                "parameter {name} at expression {id} must be Float or Vec3"
                            ));
                        }
                    },
                    Expression::Scale { force, factor } => {
                        let (Some(v), Some(f)) = (vector(force), scalar(factor)) else {
                            continue;
                        };
                        Value::Vec3(v.map(|x| x * f))
                    }
                    Expression::Add(a, b) => match (values.get(a), values.get(b)) {
                        (Some(Value::Float(x)), Some(Value::Float(y))) => Value::Float(x + y),
                        (Some(Value::Vec3(x)), Some(Value::Vec3(y))) => {
                            Value::Vec3(std::array::from_fn(|i| x[i] + y[i]))
                        }
                        _ => continue,
                    },
                    Expression::Curve { input, points } => {
                        let Some(t) = scalar(input) else { continue };
                        if !(2..=256).contains(&points.len())
                            || !points.iter().flatten().all(|v| v.is_finite())
                            || points.windows(2).any(|p| p[0][0] >= p[1][0])
                        {
                            return Err(format!("invalid curve at {id}"));
                        }
                        let i = points
                            .partition_point(|p| p[0] < t)
                            .clamp(1, points.len() - 1);
                        let [a, x] = points[i - 1];
                        let [b, y] = points[i];
                        Value::Float(x + (y - x) * ((t - a) / (b - a)).clamp(0., 1.))
                    }
                };
                if !match value {
                    Value::Float(x) => x.is_finite(),
                    Value::Vec3(v) => v.into_iter().all(f32::is_finite),
                } {
                    return Err(format!("non-finite expression {id}"));
                }
                values.insert(id, value);
            }
            if before == values.len() {
                return Err("cyclic, missing or ill-typed expression input".into());
            }
        }
        if let Some(id) = self.spawn.rate_expression {
            let Some(Value::Float(v)) = values.get(&id) else {
                return Err("expected scalar rate".into());
            };
            self.spawn.rate = *v
        }
        if let Some(id) = self.update.force_expression {
            let Some(Value::Vec3(v)) = values.get(&id) else {
                return Err("expected vec3 force".into());
            };
            self.update.gravity = *v
        }
        Ok(())
    }
}
fn zero(v: f32) -> f32 {
    if v == 0.0 { 0.0 } else { v }
}
fn normalize(v: &mut VfxParameterValue3d) -> &'static str {
    use VfxParameterValue3d::*;
    match v {
        Float { value } => {
            *value = zero(*value);
            "float"
        }
        Vec2 { value } => {
            *value = value.map(zero);
            "vec2"
        }
        Vec3 { value } => {
            *value = value.map(zero);
            "vec3"
        }
        Vec4 { value } => {
            *value = value.map(zero);
            "vec4"
        }
        Bool { .. } => "bool",
        Uint { .. } => "uint",
        Int { .. } => "int",
    }
}
fn lower(
    name: String,
    node: VfxEmitterNode,
    sub_emitters: Vec<VfxSubEmitterRule3d>,
) -> VfxEmitterDef3d {
    let VfxEmitterNode {
        spawn: s,
        initialize: i,
        update: u,
        outputs: o,
        ..
    } = node;
    let c = u.collision;
    let mut bursts: Vec<_> = s
        .bursts
        .into_iter()
        .map(|b| VfxBurst3d {
            time: zero(b.time),
            count: b.count,
        })
        .collect();
    bursts.sort_unstable_by(|a, b| a.time.total_cmp(&b.time).then(a.count.cmp(&b.count)));
    VfxEmitterDef3d {
        name,
        capacity: s.capacity,
        spawn_rate: zero(s.rate),
        bursts,
        shape: i.shape,
        shape_extents: i.shape_extents.map(zero),
        lifetime: i.lifetime.map(zero),
        speed: i.speed.map(zero),
        gravity: u.gravity.map(zero),
        wind: u.wind.map(zero),
        drag: zero(u.drag),
        collision: VfxCollision3d {
            depth: c.depth,
            terrain: c.terrain,
            analytical: c.analytical,
            radius: zero(c.radius),
            friction: zero(c.friction),
            restitution: zero(c.restitution),
        },
        trail: o.trail.map(|t| VfxTrail3d {
            max_trails: t.max_trails,
            samples_per_trail: t.samples_per_trail,
            lifetime: zero(t.lifetime),
            width: zero(t.width),
        }),
        sub_emitters,
        renderer: o.renderer,
        atlas_grid: o.atlas_grid,
        blend: o.blend,
        lit: o.lit,
        soft_depth: zero(o.soft_depth),
        texture: o.texture,
        mesh: o.mesh,
        shader: o.shader,
    }
}
// The codec validates indices and total budgets before this bounded walk.
fn event_error(d: &VfxEffect3dDescriptor) -> Option<(usize, &'static str)> {
    for start in 0..d.emitters.len() {
        let mut stack = vec![(start, vec![start])];
        while let Some((i, path)) = stack.pop() {
            for rule in &d.emitters[i].sub_emitters {
                let next = rule.emitter as usize;
                if path.contains(&next) {
                    return Some((i, "event_cycle"));
                }
                if d.budgets.events_per_tick == 0 || path.len() > d.budgets.max_event_depth as usize
                {
                    return Some((i, "event_depth"));
                }
                let mut chain = path.clone();
                chain.push(next);
                stack.push((next, chain));
            }
        }
    }
    None
}
pub(crate) fn validate_effect(effect: &VfxEffect3dAsset) -> std::result::Result<(), String> {
    let d = effect.descriptor();
    if let Some((i, reason)) = event_error(d) {
        return Err(format!("nara.graph.{reason} at {}", d.emitters[i].name));
    }
    Ok(())
}
pub(super) fn compile(
    path: &str,
    bytes: &[u8],
    ctx: Option<&ImportContext<'_>>,
) -> Result<GraphProduct> {
    let docs = documents::<VfxGraphDocument>(path, bytes, ctx)?;
    let mut d = VfxEffect3dDescriptor {
        policy: docs[0].1.simulation,
        budgets: docs[0]
            .1
            .budget
            .as_ref()
            .map_or_else(|| Budget::default().limits(), Budget::limits),
        ..Default::default()
    };
    let mut emitters = BTreeMap::new();
    let mut params = BTreeMap::new();
    let mut origins = BTreeMap::new();
    let mut parameter_files = BTreeMap::new();
    d.budgets.validate().map_err(|e| error(path, "budget", e))?;
    for (index, (file, doc)) in docs.into_iter().enumerate() {
        if index != 0 && doc.budget.is_some() {
            return Err(error(
                &file,
                "budget",
                "only the root graph can declare a budget",
            ));
        }
        if doc.simulation != d.policy {
            return Err(error(
                &file,
                "simulation",
                "incompatible subgraph simulation policy",
            ));
        }
        for (name, value) in doc.parameters {
            parameter_files.insert(name.clone(), file.clone());
            if name.trim().is_empty()
                || name.len() > 255
                || !value.is_finite()
                || params.insert(name.clone(), value).is_some()
            {
                return Err(at(
                    &file,
                    name,
                    "default",
                    "parameter",
                    "invalid name, non-finite or duplicate parameter",
                ));
            }
        }
        for (name, node) in doc.emitters {
            if emitters.len() >= 256 {
                return Err(error(&file, "limit", "too many emitters"));
            }
            if emitters.insert(name.clone(), node).is_some() {
                return Err(at(&file, name, "id", "duplicate_node", "duplicate emitter"));
            }
            origins.insert(name, file.clone());
        }
    }
    if emitters.len() > 256 || params.len() > 256 {
        return Err(error(path, "limit", "too many emitters or parameters"));
    }
    let indices: BTreeMap<_, _> = emitters
        .keys()
        .enumerate()
        .map(|(i, name)| (name.clone(), i as u32))
        .collect();
    for (name, value) in &params {
        let scoped = name.strip_suffix(".spawn_rate");
        if scoped.is_some_and(|emitter| !indices.contains_key(emitter))
            || ((name == "spawn_rate" || scoped.is_some())
                && !matches!(value, VfxParameterValue3d::Float { .. }))
        {
            return Err(at(
                &parameter_files[name],
                name,
                "default",
                "parameter",
                "spawn_rate requires a Float and a known emitter when scoped",
            ));
        }
    }
    for (name, mut node) in emitters {
        let file = &origins[&name];
        if !node.spawn.rate.is_finite() || !node.update.gravity.iter().all(|v| v.is_finite()) {
            return Err(at(
                file,
                &name,
                if !node.spawn.rate.is_finite() {
                    "spawn"
                } else {
                    "update"
                },
                "non_finite",
                "non-finite emitter input",
            ));
        }
        node.evaluate(&params)
            .map_err(|e| at(file, &name, "expressions", "expression", e))?;
        let mut rules = vec![];
        for event in &node.events {
            let emitter = *indices.get(&event.target).ok_or_else(|| {
                at(
                    file,
                    &name,
                    "events",
                    "event_target",
                    format!("unknown emitter {}", event.target),
                )
            })?;
            rules.push(VfxSubEmitterRule3d {
                trigger: event.trigger,
                emitter,
                spawn_count: event.spawn_count,
                cooldown: zero(event.cooldown),
            });
        }
        let emitter = lower(name.clone(), node, rules);
        d.emitters.push(emitter);
    }
    let mut parameters = BTreeMap::new();
    for (name, mut default) in params {
        parameters.insert(name.clone(), normalize(&mut default).to_owned());
        d.parameters.push(VfxParameterDecl3d { name, default });
    }
    // The wire validator is authoritative. On failure, isolate a bad emitter so
    // an error from a nested file still carries its original location.
    if let Err(failure) = d.validate() {
        // Validate prefixes to preserve cumulative particle, event and trail budgets.
        // Add one port at a time only on failure, keeping the original policy.
        let mut probe = VfxEffect3dDescriptor {
            policy: d.policy,
            budgets: d.budgets,
            ..Default::default()
        };
        for e in &d.emitters {
            probe.emitters.push(VfxEmitterDef3d {
                name: e.name.clone(),
                capacity: e.capacity,
                spawn_rate: e.spawn_rate,
                bursts: e.bursts.clone(),
                ..Default::default()
            });
            for port in ["spawn", "initialize", "update", "outputs", "events"] {
                let local = probe.emitters.last_mut().unwrap();
                match port {
                    "initialize" => {
                        local.shape_extents = e.shape_extents;
                        local.lifetime = e.lifetime;
                        local.speed = e.speed;
                    }
                    "update" => {
                        local.gravity = e.gravity;
                        local.wind = e.wind;
                        local.drag = e.drag;
                        local.collision = e.collision;
                    }
                    "outputs" => {
                        *local = e.clone();
                        local.sub_emitters.clear();
                    }
                    "events" => {
                        local.sub_emitters.clone_from(&e.sub_emitters);
                        // Forward targets were already checked against the full table.
                        for rule in &mut local.sub_emitters {
                            rule.emitter = 0;
                        }
                    }
                    _ => {}
                }
                if let Err(reason) = probe.validate() {
                    return Err(at(
                        &origins[&e.name],
                        &e.name,
                        port,
                        "invalid_effect",
                        reason,
                    ));
                }
            }
        }
        return Err(error(path, "invalid_effect", failure));
    }
    if let Some((i, reason)) = event_error(&d) {
        let name = &d.emitters[i].name;
        return Err(at(
            &origins[name],
            name,
            "events",
            reason,
            "event chain must be acyclic and within the configured depth and event budgets",
        ));
    }
    // The canonical little-endian body (zero identities) includes the resolved expression values.
    d.semantic_digest = VfxEffect3dAsset::new(d.clone())
        .map_err(|e| error(path, "encode", e))?
        .payload_digest();
    d.interface_digest = blake3::hash(
        &serde_json::to_vec(&(d.policy, &parameters, &indices))
            .map_err(|e| error(path, "digest", e))?,
    )
    .into();
    let asset = VfxEffect3dAsset::new(d).map_err(|e| error(path, "encode", e))?;
    let dependencies: Vec<_> = asset
        .dependencies()
        .map(|(r, _)| r)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if let Some(ctx) = ctx {
        let mut observed = BTreeSet::new();
        for emitter in &asset.descriptor().emitters {
            for (port, resource) in [
                ("texture", emitter.texture),
                ("mesh", emitter.mesh),
                ("shader", emitter.shader),
            ] {
                let Some(id) = resource.map(|r| r.source_id()) else {
                    continue;
                };
                if observed.insert(id) {
                    ctx.read_dependency_source_with_meta(id, 256 * 1024 * 1024)
                        .map_err(|e| {
                            at(&origins[&emitter.name], &emitter.name, port, "resource", e)
                        })?;
                }
            }
        }
    }
    Ok(GraphProduct {
        bytes: asset
            .encode_cooked()
            .map_err(|e| error(path, "encode", e))?,
        dependencies,
        parameters,
        semantic_digest: asset.semantic_digest(),
        interface_digest: asset.interface_digest(),
        payload_digest: asset.payload_digest(),
    })
}
