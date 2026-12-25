use super::{view::*, *};
use nara_ecs::{Entity, Resource};
use nara_reflect::{
    ComponentFieldPath, ComponentTypeId, ComponentValue as Cv, ComponentValueKind as Kind,
    RuntimeActionId, RuntimeActionRegistry, RuntimeCapabilities,
};
use nara_scene::{
    EntityIdentity, Name, SceneManager, SceneMember,
    spatial::{GlobalTransform, Transform},
};
use std::collections::VecDeque;
mod patch;

pub(super) fn install(p: &mut DevRuntimeProviders) {
    for view in [ObserveView::Entities, ObserveView::Components] {
        p.observe_views.remove(&view);
        p.scoped_views.insert(view, observe);
    }
    p.set_scene_revision_handler(Arc::new(|w| {
        w.get_resource::<SceneManager>()
            .map_or(0, SceneManager::revision)
    }));
    p.set_patch_handler(Arc::new(patch::apply));
    p.set_action_handler(Arc::new(|w, index, tick, id, args| {
        let result = action(w, id, args);
        ActionReceipt {
            index,
            tick,
            action_id: id.into(),
            ok: result.is_ok(),
            value: result.as_ref().ok().cloned(),
            error: result.err(),
        }
    }));
    p.set_condition_handler(Arc::new(|w, c| {
        let StepUntilCondition::EntityFieldEquals {
            entity,
            component,
            path,
            value,
        } = c
        else {
            return Err("unsupported condition".into());
        };
        let e = find(w, entity)?;
        let caps = w
            .get_resource::<RuntimeCapabilities>()
            .ok_or("no runtime capabilities")?;
        let current = caps
            .read_field(w, e, &component_id(component)?, &field(path)?)
            .map_err(|e| e.to_string())?;
        Ok(current == decode(value, Some(current.kind()))?)
    }));
    p.maintain(|w: &mut World| {
        if w.get_resource::<nara_app::RuntimeTimeSettings>()
            .is_some_and(|s| s.paused())
        {
            // Share the spatial plugin's change cursor with the normal extraction pass.
            nara_scene::spatial::register_spatial(w);
            let _ = w.run_system_cached(nara_scene::spatial::propagate_spatial);
        }
    });
}
fn component_id(id: &str) -> Result<ComponentTypeId, String> {
    ComponentTypeId::try_new(id).map_err(|e| e.to_string())
}
fn field(id: &str) -> Result<ComponentFieldPath, String> {
    if id.is_empty() {
        Ok(ComponentFieldPath::empty())
    } else {
        id.parse::<ComponentFieldPath>().map_err(|e| e.to_string())
    }
}
fn encode(v: &Cv) -> Value {
    match v {
        Cv::Null => Value::Null,
        Cv::Bool(x) => json!(x),
        Cv::I64(x) => json!(x),
        Cv::U64(x) => json!(x),
        Cv::F64(_) => json!(v.as_f64()),
        Cv::String(x) => json!(x),
        Cv::Map(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), encode(v))).collect()),
        Cv::List(l) => Value::Array(l.iter().map(encode).collect()),
        Cv::AssetReference(id) => json!(id.to_string()),
        Cv::EntityReference(id) => json!(id.to_string()),
        _ => json!(v),
    }
}
fn decode(v: &Value, hint: Option<Kind>) -> Result<Cv, String> {
    Ok(match v {
        Value::Null => Cv::Null,
        Value::Bool(b) => Cv::Bool(*b),
        Value::String(s) => match hint {
            Some(Kind::EntityRef) => {
                Cv::EntityReference(s.parse().map_err(|_| "invalid entity UUID")?)
            }
            Some(Kind::AssetRef) => {
                Cv::AssetReference(s.parse().map_err(|_| "invalid asset UUID")?)
            }
            _ => Cv::String(s.clone()),
        },
        Value::Number(n) if hint == Some(Kind::U64) => {
            Cv::U64(n.as_u64().ok_or("expected unsigned integer")?)
        }
        Value::Number(n) if hint != Some(Kind::F64) && n.is_i64() => {
            Cv::I64(n.as_i64().ok_or("invalid integer")?)
        }
        Value::Number(n) => {
            Cv::f64(n.as_f64().ok_or("invalid number")?).map_err(|e| e.to_string())?
        }
        Value::Array(l) => Cv::List(
            l.iter()
                .map(|v| decode(v, None))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(m) => Cv::Map(
            m.iter()
                .map(|(k, v)| Ok((k.clone(), decode(v, None)?)))
                .collect::<Result<_, String>>()?,
        ),
    })
}
fn action(w: &mut World, id: &str, args: &serde_json::Map<String, Value>) -> Result<Value, String> {
    let id = RuntimeActionId::new(id).map_err(|e| e.to_string())?;
    let descriptor = w
        .get_resource::<RuntimeActionRegistry>()
        .and_then(|r| r.describe_actions().into_iter().find(|a| a.id == id))
        .ok_or("action is not callable")?;
    let args = args
        .iter()
        .map(|(key, value)| {
            let hint = descriptor
                .params
                .iter()
                .find(|p| p.name == *key)
                .map(|p| p.kind);
            Ok((key.clone(), decode(value, hint)?))
        })
        .collect::<Result<_, String>>()?;
    RuntimeActionRegistry::invoke_action(w, &id, args)
        .map(|v| encode(&v))
        .map_err(|e| e.to_string())
}
fn instance(w: &World, e: Entity) -> Option<u64> {
    w.get::<SceneMember>(e).map(|m| m.0.raw())
}
fn observe(
    w: &mut World,
    q: &ObserveRequest,
    stamp: SessionSampleStamp,
) -> Result<ObserveResponse, String> {
    let f = &q.filter;
    let mut items = vec![];
    let mut count = 0;
    let caps = w.get_resource::<RuntimeCapabilities>();
    let descriptors = caps.map(|c| c.describe_components()).unwrap_or_default();
    for e in entities(w).collect::<Vec<_>>() {
        let uuid = w.get::<EntityIdentity>(e).map(|id| id.0.to_string());
        let name = w.get::<Name>(e).map(Name::as_str);
        let scene = instance(w, e);
        if f.entity_uuid.is_some() && uuid != f.entity_uuid
            || f.scene_instance.is_some() && scene != f.scene_instance
            || f.name_prefix
                .as_ref()
                .is_some_and(|s| !name.is_some_and(|n| n.starts_with(s)))
        {
            continue;
        }
        let limit = f.limit.unwrap_or(256).min(512);
        if items.len() >= limit {
            if q.view == ObserveView::Entities
                || w.get_resource::<RuntimeCapabilities>().is_some_and(|caps| {
                    caps.list_entity_components(w, e)
                        .iter()
                        .any(|id| f.component.as_deref().is_none_or(|v| v == id.as_str()))
                })
            {
                count += 1;
            }
            continue;
        }
        let mut item =
            json!({"entity":label(w,e),"entity_uuid":uuid,"name":name,"scene_instance":scene});
        if q.view == ObserveView::Entities {
            #[cfg(feature = "render-data-3d")]
            if let Some(multi) = w.get::<nara_render_data_3d::MultiMesh3d>(e) {
                let live = w
                    .get_resource::<SceneManager>()
                    .and_then(|manager| manager.address_of(w, e));
                item["identity_verified"] = json!(live.is_some());
                item["multi_mesh"] = json!({
                    "instance_count": multi.instances.as_slice().len(),
                    "instance_revision": multi.instances.revision(),
                });
                if let Some(address) = live {
                    item["multi_mesh"]["scene_instance"] = json!(address.instance.raw());
                    item["multi_mesh"]["entity_uuid"] = json!(address.entity.to_string());
                } else {
                    item["entity"] = json!(format!("{e:?}"));
                }
            }
            if let Some(t) = w.get::<Transform>(e) {
                item["transform"] = json!(t.matrix().to_cols_array())
            }
            if let Some(t) = w.get::<GlobalTransform>(e) {
                item["global_transform"] = json!(t.matrix().to_cols_array())
            }
        } else {
            let mut components = vec![];
            for d in &descriptors {
                let id = d.component.as_str();
                if f.component.as_deref().is_some_and(|c| c != id) {
                    continue;
                }
                if let Ok(value) =
                    w.resource::<RuntimeCapabilities>()
                        .read_component(w, e, &d.component)
                {
                    let value = encode(&value);
                    let mut fields = vec![];
                    let mut pending = vec![(String::new(), &value)];
                    while let Some((path, v)) = pending.pop() {
                        if let Some(map) = v.as_object() {
                            for (k, child) in map.iter().rev() {
                                let child_path = if path.is_empty() {
                                    k.clone()
                                } else {
                                    format!("{path}.{k}")
                                };
                                pending.push((child_path, child));
                            }
                        } else {
                            fields.push(json!({
                                "path":path,"value":v,"field_version":patch::version(w,e,&d.component,&path)
                            }));
                        }
                    }
                    components.push(json!({"component":id,"fields":fields,"field_version":patch::version(w,e,&d.component,"")}));
                }
            }
            if components.is_empty() {
                continue;
            }
            item["components"] = json!(components);
        }
        count += 1;
        items.push(item);
    }
    let actions = w
        .get_resource::<RuntimeActionRegistry>()
        .map(RuntimeActionRegistry::describe_actions)
        .unwrap_or_default();
    Ok(response(
        q,
        stamp,
        count,
        items.len(),
        json!({"items":items,"registered_actions":actions,
            "callable_actions":actions.iter().map(|a|a.id.as_str()).collect::<Vec<_>>()}),
    ))
}
