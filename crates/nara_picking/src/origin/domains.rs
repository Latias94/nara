use nara_ecs::{
    Entity, Has, Query, SystemParam,
    bevy_ecs::{
        entity::Entities,
        entity_disabling::DefaultQueryFilters,
        query::{FilteredAccess, QueryFilter, ReadOnlyQueryData},
        system::{ParamBuilder, QueryParamBuilder, SystemParamBuilder},
    },
};
use nara_scene::spatial::{ChildOf, OriginExempt};

#[cfg(feature = "3d")]
use nara_ecs::{EntityHashMap, Res, ResMut, Resource};

/// Structural queries follow links across every registered disabling component.
/// Candidate and display-object queries retain Bevy's default filters.
pub(crate) fn structural<D: ReadOnlyQueryData + 'static, F: QueryFilter + 'static>()
-> impl SystemParamBuilder<Query<'static, 'static, D, F>> + Send + Sync {
    QueryParamBuilder::new(|builder| {
        let mut access = FilteredAccess::default();
        for id in builder
            .world()
            .get_resource::<DefaultQueryFilters>()
            .into_iter()
            .flat_map(DefaultQueryFilters::disabling_ids)
        {
            access.access_mut().add_archetypal(id);
        }
        builder.extend_access(access);
    })
}

#[derive(SystemParam)]
#[system_param(builder)]
pub(crate) struct OriginDomains<'w, 's> {
    nodes: Query<
        'w,
        's,
        (Option<&'static ChildOf>, Has<OriginExempt>),
        nara_ecs::Allow<nara_ecs::Disabled>,
    >,
    entities: &'w Entities,
    #[cfg(feature = "3d")]
    fallback: DirectDomains<'w, 's>,
}

impl OriginDomains<'_, '_> {
    pub(crate) fn builder() -> impl SystemParamBuilder<OriginDomains<'static, 'static>> + Send + Sync
    {
        OriginDomainsBuilder {
            nodes: structural(),
            entities: ParamBuilder,
            #[cfg(feature = "3d")]
            fallback: DirectDomainsBuilder {
                _install: nara_ecs::bevy_ecs::system::LocalBuilder(InstallLinks),
                links: ParamBuilder,
                archetypes: ParamBuilder,
                components: ParamBuilder,
            },
        }
    }

    pub(crate) fn is_exempt(&self, mut entity: Entity) -> bool {
        for _ in 0..self.entities.len() {
            let (parent, exempt) = match self.nodes.get(entity) {
                Ok((parent, exempt)) => (parent.map(ChildOf::parent), exempt),
                #[cfg(feature = "3d")]
                Err(_) => {
                    let Ok(location) = self.entities.get_spawned(entity) else {
                        break;
                    };
                    let Some(links) = &self.fallback.links else {
                        break;
                    };
                    let exempt = self
                        .fallback
                        .components
                        .component_id::<OriginExempt>()
                        .is_some_and(|id| {
                            self.fallback.archetypes[location.archetype_id].contains(id)
                        });
                    (links.0.get(&entity).copied(), exempt)
                }
                #[cfg(not(feature = "3d"))]
                Err(_) => break,
            };
            if exempt {
                return true;
            }
            let Some(parent) = parent else { break };
            entity = parent;
        }
        false
    }
}

// A caller embedding RayPickQuery3d in its own system does not supply our builder.
// ChildOf is immutable. In worlds with custom filters, index its insertions and
// removals once per world so the default parameter can still cross hidden links
// without borrowing the entire world or changing its default filters.
#[cfg(feature = "3d")]
#[derive(Resource)]
struct ParentLinks(EntityHashMap<Entity>);
#[cfg(feature = "3d")]
struct InstallLinks;
#[cfg(feature = "3d")]
#[derive(SystemParam)]
#[system_param(builder)]
struct DirectDomains<'w, 's> {
    _install: nara_ecs::Local<'s, InstallLinks>,
    links: Option<Res<'w, ParentLinks>>,
    archetypes: &'w nara_ecs::bevy_ecs::archetype::Archetypes,
    components: &'w nara_ecs::bevy_ecs::component::Components,
}

#[cfg(feature = "3d")]
impl nara_ecs::FromWorld for InstallLinks {
    fn from_world(world: &mut nara_ecs::World) -> Self {
        use nara_ecs::{
            On,
            lifecycle::{Insert, Remove},
        };
        if !world.contains_resource::<ParentLinks>()
            && world
                .get_resource::<DefaultQueryFilters>()
                .is_some_and(|filters| {
                    filters
                        .disabling_ids()
                        .any(|id| Some(id) != world.component_id::<nara_ecs::Disabled>())
                })
        {
            let mut parents = nara_ecs::query_including_disabled::<(Entity, &ChildOf), ()>(world);
            let links = parents.iter(world).map(|(e, p)| (e, p.parent())).collect();
            world.insert_resource(ParentLinks(links));
            world.add_observer((structural(), ParamBuilder).build_system(
                |event: On<Insert<ChildOf>>,
                 parents: Query<&ChildOf>,
                 mut links: ResMut<ParentLinks>| {
                    if let Ok(parent) = parents.get(event.entity) {
                        links.0.insert(event.entity, parent.parent());
                    }
                },
            ));
            world.add_observer(
                |event: On<Remove<ChildOf>>, mut links: ResMut<ParentLinks>| {
                    links.0.remove(&event.entity);
                },
            );
        }
        Self
    }
}
