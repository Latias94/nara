use nara_asset::{
    AssetDatabaseError, AssetDependencyGraph, AssetError, AssetEvents, AssetHandleId, AssetPath,
    AssetPathScope, AssetRecord, AssetRef, AssetRefError, AssetRefExportPolicy, AssetRefExt,
    AssetReferenceResolver, AssetResidencyStats, AssetResidencyTracker, AssetServer,
    AssetSourceKind, AssetSourcePath, AssetStateError, AssetStates, Assets, Handle,
    ProjectAssetDatabase,
};

const fn dependency_graph(server: &AssetServer) -> &AssetDependencyGraph {
    AssetServer::dependency_graph(server)
}

const fn resolver<'a>(
    database: &'a ProjectAssetDatabase,
    scope: &'a AssetPathScope,
) -> AssetReferenceResolver<'a> {
    ProjectAssetDatabase::resolver(database, scope)
}

#[test]
fn facade_methods_keep_their_receivers_and_const_access() {
    let graph: fn(&AssetServer) -> &AssetDependencyGraph = AssetServer::dependency_graph;
    let reserve: fn(&mut AssetServer, AssetSourcePath) -> Result<AssetHandleId, AssetError> =
        AssetServer::reserve_path_id;
    let stats: fn(&AssetResidencyTracker<u8>) -> AssetResidencyStats = AssetResidencyTracker::stats;
    let insert: fn(&mut ProjectAssetDatabase, AssetRecord) -> Result<(), AssetDatabaseError> =
        ProjectAssetDatabase::insert;
    type Add = fn(&mut Assets<u8>, &mut AssetServer, u8) -> Result<Handle<u8>, AssetError>;
    let add: Add = Assets::add;
    type Retire = fn(
        &mut Assets<u8>,
        Handle<u8>,
        &mut AssetServer,
        &mut AssetStates,
        &mut AssetEvents,
    ) -> Result<Option<u8>, AssetStateError>;
    let retire: Retire = Assets::retire;

    let mut server = AssetServer::new();
    let mut store = Assets::default();
    let handle = add(&mut store, &mut server, 7).unwrap();
    assert_eq!(
        retire(
            &mut store,
            handle,
            &mut server,
            &mut AssetStates::new(),
            &mut AssetEvents::new()
        )
        .unwrap(),
        Some(7)
    );
    assert!(std::ptr::eq(graph(&server), dependency_graph(&server)));
    assert_eq!(stats(&AssetResidencyTracker::default()).resident_count, 0);
    let path = AssetSourcePath::new("item.png").unwrap();
    reserve(&mut server, path.clone()).unwrap();
    let mut database = ProjectAssetDatabase::default();
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    insert(
        &mut database,
        AssetRecord::new(id, path, AssetSourceKind::Image),
    )
    .unwrap();
    assert!(std::ptr::eq(
        resolver(&database, &AssetPathScope::ROOT).database(),
        &database
    ));
}

struct ClientReference(AssetRef);

impl AssetRefExt for ClientReference {
    fn resolve<T: 'static>(
        &self,
        server: &mut AssetServer,
        scope: &AssetPathScope,
    ) -> Result<Handle<T>, AssetRefError> {
        self.0.resolve(server, scope)
    }

    fn resolve_with_database<T: 'static>(
        &self,
        server: &mut AssetServer,
        resolver: AssetReferenceResolver<'_>,
    ) -> Result<Handle<T>, AssetRefError> {
        self.0.resolve_with_database(server, resolver)
    }

    fn resolve_with_database_as<T: 'static>(
        &self,
        server: &mut AssetServer,
        resolver: AssetReferenceResolver<'_>,
        expected: &AssetSourceKind,
    ) -> Result<Handle<T>, AssetRefError> {
        self.0.resolve_with_database_as(server, resolver, expected)
    }

    fn validate_with_database_as<'a>(
        &self,
        resolver: AssetReferenceResolver<'a>,
        expected: &AssetSourceKind,
    ) -> Result<&'a AssetRecord, AssetRefError> {
        self.0.validate_with_database_as(resolver, expected)
    }

    fn from_handle<T: 'static>(
        server: &AssetServer,
        handle: Handle<T>,
        scope: &AssetPathScope,
    ) -> Result<Self, AssetRefError> {
        AssetRef::from_handle(server, handle, scope).map(Self)
    }

    fn from_handle_with_policy<T: 'static>(
        server: &AssetServer,
        handle: Handle<T>,
        scope: &AssetPathScope,
        policy: AssetRefExportPolicy,
    ) -> Result<Self, AssetRefError> {
        AssetRef::from_handle_with_policy(server, handle, scope, policy).map(Self)
    }
}

#[test]
fn downstream_references_can_implement_the_facade_trait() {
    let scope = AssetPathScope::ROOT;
    let reference = ClientReference(AssetRef::Path(AssetPath::new("item.png").unwrap()));
    let mut server = AssetServer::new();
    let handle = reference.resolve::<u8>(&mut server, &scope).unwrap();
    assert_eq!(
        ClientReference::from_handle(&server, handle, &scope)
            .unwrap()
            .0,
        reference.0
    );
}
