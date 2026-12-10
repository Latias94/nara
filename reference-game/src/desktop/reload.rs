use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    future::Future,
    io::{self, Write},
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Instant,
};

use nara::{
    app::FrameExecutionStart,
    asset::{
        AssetEvents, AssetProductRef, AssetStates, ImportedProductId, NpakEntryKind, PreparedAsset,
        prepare_asset_product, set_runtime_asset_source,
    },
    audio::AudioClipLoader,
    ecs::{Mut, NonSend, bevy_ecs::error::Result as SystemResult, schedule::IntoScheduleConfigs},
    prelude::*,
    render_core::image::ImageAssetLoader,
    render_wgpu::desktop::DesktopPresentation,
    render2d::{
        animation::{
            SpriteAnimationHydrationSet, SpriteAnimationLoader, validate_sprite_animation_clip,
        },
        camera::CameraSourceHydrationSet,
        material::{SpriteMaterialBindingAsset, SpriteMaterialLoader},
        sprite::SpriteSourceHydrationSet,
        tilemap::{TileSetLoader, TilemapSourceHydrationSet},
    },
    scene::{
        ResolveTilemapAssets,
        animation::{
            AnimationHydrationSet, PropertyAnimationLoader, PropertyAppliers,
            validate_prepared_animation,
        },
        cooked::PreparedScene,
    },
    tasks::{Task, io_pool},
    ui::{Ui, UiPresentation},
};
use nara_asset::watch::{AssetWatcher, RELOAD_RETRY_DELAYS, is_transient_reload_error};

use crate::{
    arena::source::{SceneLayers, SourceProject},
    campaign::{Campaign, resolve_switch},
    scene_roles::Pilot,
    simulation::{bind_arena, validate_arena},
};

use super::{hud::HudState, open_development_assets, presented_game, world::dress_arena};

#[derive(Resource)]
pub(super) struct Reload {
    source: Arc<ReloadSource>,
    active: AssetId,
    current: Option<SceneAsset>,
    task: Option<Task<Option<ReloadAttempt>>>,
    retry: Option<ReloadRetry>,
    last_error: Option<String>,
    trace: bool,
    report: Option<ReloadFrame>,
}

struct ReloadSource {
    root: PathBuf,
    project: SourceProject,
    layers: SceneLayers,
    watcher: AssetWatcher,
}

#[derive(Clone, Copy)]
struct ReloadRetry {
    at: Instant,
    attempt: usize,
}

struct ReloadAttempt {
    index: usize,
    result: Result<ReloadContent, ReloadFailure>,
}

struct ReloadFailure {
    message: String,
    transient: bool,
}

struct ReloadContent {
    assets: RuntimeAssetSource,
    scene: SceneAsset,
    dependencies: BTreeMap<AssetProductRef, Dependency>,
}

enum Dependency {
    Image(PreparedAsset<ImageAsset>),
    Material(PreparedAsset<SpriteMaterialBindingAsset>),
    Audio(Box<PreparedAsset<AudioClip>>),
    TileSet(PreparedAsset<TileSetAsset>),
    SpriteAnimation(PreparedAsset<SpriteAnimationSet>),
    PropertyAnimation(PreparedAsset<PropertyAnimationClip>),
}

impl ReloadSource {
    fn prepare(&self, active: AssetId, retry: Option<usize>) -> Option<ReloadAttempt> {
        let index = match self.watcher.take_changed() {
            Ok(true) => 0,
            Ok(false) => retry?,
            Err(error) => {
                return Some(ReloadAttempt {
                    index: 0,
                    result: Err(ReloadFailure {
                        message: format!("could not refresh the asset watch: {error}"),
                        transient: false,
                    }),
                });
            }
        };
        Some(ReloadAttempt {
            index,
            result: self.read_content(active).map_err(|error| ReloadFailure {
                transient: is_transient_reload_error(error.as_ref()),
                message: error.to_string(),
            }),
        })
    }

    fn read_content(&self, active: AssetId) -> Result<ReloadContent, Box<dyn Error>> {
        let assets = open_development_assets(&self.root)?;
        let document = self.layers.read(&self.project, &assets, active)?;
        let scene = self.project.cook(&document)?;
        let dependencies = stage_dependencies(&assets, &scene)?;
        Ok(ReloadContent {
            assets,
            scene,
            dependencies,
        })
    }
}

fn stage_dependencies(
    source: &RuntimeAssetSource,
    scene: &SceneAsset,
) -> Result<BTreeMap<AssetProductRef, Dependency>, Box<dyn Error>> {
    let mut pending: BTreeSet<_> = scene.asset_dependencies().iter().copied().collect();
    let mut dependencies = BTreeMap::new();
    while let Some(reference) = pending.pop_first() {
        if dependencies.contains_key(&reference) {
            continue;
        }
        let value = match source.backend().product_kind(reference)? {
            Some(NpakEntryKind::Image) => {
                Dependency::Image(prepare_asset_product(source, reference, &ImageAssetLoader)?)
            }
            Some(NpakEntryKind::Material) => Dependency::Material(prepare_asset_product(
                source,
                reference,
                &SpriteMaterialLoader,
            )?),
            Some(NpakEntryKind::Audio) => Dependency::Audio(Box::new(prepare_asset_product(
                source,
                reference,
                &AudioClipLoader,
            )?)),
            Some(NpakEntryKind::TileSet) => {
                let prepared = prepare_asset_product(source, reference, &TileSetLoader)?;
                let image = AssetProductRef::primary(prepared.value().image);
                source
                    .backend()
                    .validate_product_kind(image, NpakEntryKind::Image)?;
                pending.insert(image);
                Dependency::TileSet(prepared)
            }
            Some(NpakEntryKind::SpriteAnimation) => Dependency::SpriteAnimation(
                prepare_asset_product(source, reference, &SpriteAnimationLoader)?,
            ),
            Some(NpakEntryKind::PropertyAnimation) => Dependency::PropertyAnimation(
                prepare_asset_product(source, reference, &PropertyAnimationLoader)?,
            ),
            kind => {
                return Err(
                    format!("could not reload dependency {reference} with kind {kind:?}").into(),
                );
            }
        };
        dependencies.insert(reference, value);
    }
    Ok(dependencies)
}

fn validate_scene_dependencies(
    scene: &PreparedScene<'_>,
    dependencies: &BTreeMap<AssetProductRef, Dependency>,
    appliers: &PropertyAppliers,
) -> Result<(), String> {
    for row in scene.rows() {
        if let Some(map) = row.get::<TilemapSource>() {
            let Some(Dependency::TileSet(tileset)) =
                dependencies.get(&AssetProductRef::primary(map.tileset))
            else {
                return Err(format!("missing staged tileset {}", map.tileset));
            };
            map.validate_tile_indices(tileset.value().tiles.len())
                .map_err(|error| error.to_string())?;
        }
        if let Some(source) = row.get::<SpriteAnimatorSource>() {
            let set = match dependencies.get(&AssetProductRef::primary(source.set)) {
                Some(Dependency::SpriteAnimation(set)) => Some(set.value()),
                _ => None,
            };
            let validate_clip = |clip: &str| {
                validate_sprite_animation_clip(row.id(), source.set, clip, set)
                    .map_err(|error| error.to_string())
            };
            validate_clip(&source.clip)?;
            if row.get::<Pilot>().is_some() {
                // The flight controls select both clips regardless of the authored default.
                for clip in ["idle", "thrust"] {
                    if source.clip != clip {
                        validate_clip(clip)?;
                    }
                }
            }
        }
        if let Some(source) = row.get::<AnimationSource>() {
            let Some(Dependency::PropertyAnimation(clip)) =
                dependencies.get(&AssetProductRef::primary(source.clip))
            else {
                return Err(format!(
                    "entity {} is missing staged property animation {}",
                    row.id(),
                    source.clip,
                ));
            };
            validate_prepared_animation(scene, row.id(), clip.value(), appliers).map_err(
                |error| {
                    format!(
                        "entity {} property animation {}: {error}",
                        row.id(),
                        source.clip
                    )
                },
            )?;
        }
    }
    Ok(())
}

fn retired_dependencies(
    world: &World,
    previous: Option<&SceneAsset>,
    staged: &BTreeMap<AssetProductRef, Dependency>,
) -> BTreeSet<AssetProductRef> {
    let mut retired = BTreeSet::new();
    let server = world.resource::<AssetServer>();
    let tilesets = world.resource::<Assets<TileSetAsset>>();
    for &reference in previous
        .into_iter()
        .flat_map(SceneAsset::asset_dependencies)
    {
        retired.insert(reference);
        // The resident tileset still identifies the old atlas before its slot is updated.
        if let Some(tileset) = server
            .get_product_handle(reference)
            .and_then(|handle| tilesets.get(handle))
        {
            retired.insert(AssetProductRef::primary(tileset.image));
        }
    }
    retired.retain(|reference| !staged.contains_key(reference));
    retired
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ReloadChanges {
    images: usize,
    materials: usize,
    audio: usize,
    tilesets: usize,
    sprite_animations: usize,
    property_animations: usize,
}

struct ReloadFrame {
    applied: u64,
    scene: bool,
    changes: ReloadChanges,
    reported: AtomicBool,
}

impl Reload {
    pub fn new(
        root: PathBuf,
        project: SourceProject,
        layers: SceneLayers,
        active: AssetId,
        current: Option<SceneAsset>,
        watcher: AssetWatcher,
    ) -> Self {
        Self {
            source: Arc::new(ReloadSource {
                root,
                project,
                layers,
                watcher,
            }),
            active,
            current,
            task: None,
            retry: None,
            last_error: None,
            trace: std::env::var_os("NARA_RELOAD_TRACE").is_some_and(|value| value == "1"),
            report: None,
        }
    }

    pub fn install(self, app: &mut App) -> Result<(), Box<dyn Error>> {
        app.insert_resource(self)?
            .add_systems(
                CoreStage::TaskUpdate,
                reload_if_changed
                    .after(resolve_switch)
                    .before(SpriteSourceHydrationSet)
                    .before(ResolveTilemapAssets)
                    .before(TilemapSourceHydrationSet)
                    .before(SpriteAnimationHydrationSet)
                    .before(AnimationHydrationSet)
                    .before(CameraSourceHydrationSet)
                    .before(dress_arena),
            )?
            .add_systems(Last, observe_presentation)?;
        Ok(())
    }

    pub fn notified(&self) -> bool {
        self.task.as_ref().map_or_else(
            || {
                self.source.watcher.change_is_ready()
                    || self.retry.is_some_and(|retry| Instant::now() >= retry.at)
            },
            Task::is_finished,
        )
    }

    pub fn observe(&self, presentation: &DesktopPresentation, hud: Option<UiPresentation>) {
        let Some(report) = &self.report else { return };
        let Some((frame, _)) = presented_game(presentation, hud) else {
            return;
        };
        if frame.frame_index < report.applied || report.reported.swap(true, Ordering::Relaxed) {
            return;
        }
        let changes = &report.changes;
        let _ = writeln!(
            io::stdout().lock(),
            "NIGHT_RELAY_RELOAD applied_frame={} presented_frame={} scene={} images={} materials={} \
             audio={} tilesets={} sprite_animations={} property_animations={}",
            report.applied,
            frame.frame_index,
            report.scene,
            changes.images,
            changes.materials,
            changes.audio,
            changes.tilesets,
            changes.sprite_animations,
            changes.property_animations,
        );
        let _ = io::stdout().flush();
    }

    fn advance(&mut self, world: &mut World, now: Instant) {
        if let Some(task) = &mut self.task {
            if let Poll::Ready(attempt) =
                Pin::new(task).poll(&mut Context::from_waker(Waker::noop()))
            {
                self.task = None;
                if let Some(attempt) = attempt {
                    self.finish_attempt(world, now, attempt);
                }
            }
            return;
        }

        let source = Arc::clone(&self.source);
        let retry = self
            .retry
            .filter(|retry| now >= retry.at)
            .map(|retry| retry.attempt);
        let active = self.active;
        self.task = Some(io_pool().spawn(async move { source.prepare(active, retry) }));
    }

    fn follow_sector(&mut self, active: AssetId, now: Instant) {
        if self.active != active {
            self.active = active;
            self.current = None;
            if self.task.take().is_some() || self.retry.is_some() {
                self.retry = Some(ReloadRetry {
                    at: now,
                    attempt: 0,
                });
            }
        }
    }

    fn finish_attempt(&mut self, world: &mut World, now: Instant, attempt: ReloadAttempt) {
        let result = attempt.result.and_then(|content| {
            self.publish(world, content).map_err(|error| ReloadFailure {
                message: error.to_string(),
                transient: false,
            })
        });
        self.retry = None;
        match result {
            Ok(()) => self.last_error = None,
            Err(error) => {
                if error.transient
                    && let Some(&delay) = RELOAD_RETRY_DELAYS.get(attempt.index)
                {
                    self.retry = Some(ReloadRetry {
                        at: now + delay,
                        attempt: attempt.index + 1,
                    });
                } else if self.last_error.as_ref() != Some(&error.message) {
                    eprintln!(
                        "Night Relay kept its current scene and assets after a reload error: {}",
                        error.message
                    );
                    self.last_error = Some(error.message);
                }
            }
        }
    }

    fn publish(&mut self, world: &mut World, content: ReloadContent) -> Result<(), Box<dyn Error>> {
        let resident = primary_handle(world, self.active)?
            .and_then(|handle| world.resource::<Assets<SceneAsset>>().get(handle));
        let previous = self.current.as_ref().or(resident);
        let scene_changed =
            previous.is_none_or(|previous| previous.bytes() != content.scene.bytes());
        world.resource::<SceneRegistry>().validate_asset(
            self.active,
            &content.scene,
            &content.assets,
            |scene| {
                validate_arena(scene)?;
                validate_scene_dependencies(
                    scene,
                    &content.dependencies,
                    world.resource::<PropertyAppliers>(),
                )
            },
        )?;
        let server = world.resource::<AssetServer>();
        for (&product, dependency) in &content.dependencies {
            match dependency {
                Dependency::Image(_) => server.validate_product_type::<ImageAsset>(product)?,
                Dependency::Material(_) => {
                    server.validate_product_type::<SpriteMaterialBindingAsset>(product)?;
                }
                Dependency::Audio(_) => server.validate_product_type::<AudioClip>(product)?,
                Dependency::TileSet(_) => server.validate_product_type::<TileSetAsset>(product)?,
                Dependency::SpriteAnimation(_) => {
                    server.validate_product_type::<SpriteAnimationSet>(product)?
                }
                Dependency::PropertyAnimation(_) => {
                    server.validate_product_type::<PropertyAnimationClip>(product)?
                }
            }
        }
        if scene_changed {
            let product = AssetProductRef::primary(self.active);
            server.validate_product_type::<SceneAsset>(product)?;
            content
                .assets
                .backend()
                .validate_product_kind(product, NpakEntryKind::Scene)?;
        }
        let retired = retired_dependencies(world, previous, &content.dependencies);
        set_runtime_asset_source(world, content.assets)?;
        let mut changes = ReloadChanges::default();
        for (reference, dependency) in content.dependencies {
            match dependency {
                Dependency::Image(image) => {
                    changes.images +=
                        usize::from(publish_asset(world, reference, image, |old, new| {
                            old.content_hash() == new.content_hash()
                        })?);
                }
                Dependency::Material(binding) => {
                    changes.materials +=
                        usize::from(publish_asset(world, reference, binding, |old, new| {
                            old.0.uniform_bytes() == new.0.uniform_bytes()
                                && old.0.generation().shader().digest()
                                    == new.0.generation().shader().digest()
                        })?);
                }
                Dependency::Audio(clip) => {
                    changes.audio += usize::from(publish_asset(
                        world,
                        reference,
                        *clip,
                        AudioClip::same_content,
                    )?);
                }
                Dependency::TileSet(tileset) => {
                    changes.tilesets +=
                        usize::from(publish_asset(world, reference, tileset, PartialEq::eq)?);
                }
                Dependency::SpriteAnimation(set) => {
                    changes.sprite_animations +=
                        usize::from(publish_asset(world, reference, set, PartialEq::eq)?);
                }
                Dependency::PropertyAnimation(clip) => {
                    changes.property_animations +=
                        usize::from(publish_asset(world, reference, clip, PartialEq::eq)?);
                }
            }
        }
        if scene_changed {
            let instance = switch_scene_asset_sync(world, self.active, &content.scene)?;
            bind_arena(world, instance, false).map_err(|error| error.to_string())?;
            publish_asset(
                world,
                AssetProductRef::primary(self.active),
                PreparedAsset::from_value(content.scene.clone()),
                |_, _| false,
            )?;
        }
        for reference in retired {
            changes.images += usize::from(retire_asset::<ImageAsset>(world, reference)?);
            changes.materials += usize::from(retire_asset::<SpriteMaterialBindingAsset>(
                world, reference,
            )?);
            changes.audio += usize::from(retire_asset::<AudioClip>(world, reference)?);
            changes.tilesets += usize::from(retire_asset::<TileSetAsset>(world, reference)?);
            changes.sprite_animations +=
                usize::from(retire_asset::<SpriteAnimationSet>(world, reference)?);
            changes.property_animations +=
                usize::from(retire_asset::<PropertyAnimationClip>(world, reference)?);
        }
        self.current = Some(content.scene);
        if self.trace && (scene_changed || changes != ReloadChanges::default()) {
            self.report = Some(ReloadFrame {
                applied: world.resource::<FrameExecutionStart>().frame(),
                scene: scene_changed,
                changes,
                reported: AtomicBool::new(false),
            });
        }
        Ok(())
    }
}

fn reload_if_changed(world: &mut World) -> SystemResult {
    let campaign = world.resource::<Campaign>();
    if campaign.pending.is_some() {
        return Ok(());
    }
    let active = campaign.sector.asset()?;
    let now = Instant::now();
    world.resource_scope(|world, mut reload: Mut<Reload>| {
        reload.follow_sector(active, now);
        if reload.notified() {
            reload.advance(world, now);
        }
    });
    Ok(())
}

fn observe_presentation(
    presentation: Res<DesktopPresentation>,
    ui: NonSend<Ui>,
    hud: Option<Res<HudState>>,
    reload: Res<Reload>,
) {
    reload.observe(&presentation, hud.and_then(|hud| ui.presentation(hud.id())));
}

fn primary_handle<T: Asset>(
    world: &World,
    id: AssetId,
) -> Result<Option<Handle<T>>, Box<dyn Error>> {
    let product = AssetProductRef::new(id.into(), ImportedProductId::PRIMARY)?;
    Ok(world.resource::<AssetServer>().get_product_handle(product))
}

fn publish_asset<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
    prepared: PreparedAsset<T>,
    unchanged: impl FnOnce(&T, &T) -> bool,
) -> Result<bool, Box<dyn Error>> {
    let handle = world
        .resource_mut::<AssetServer>()
        .load_product::<T>(reference)?;
    if world
        .resource::<Assets<T>>()
        .get(handle)
        .is_some_and(|old| unchanged(old, prepared.value()))
        && world
            .resource::<AssetStates>()
            .state(handle.id())
            .is_some_and(|state| state.dependencies() == prepared.dependencies())
    {
        return Ok(false);
    }
    prepared.publish(world, handle)?;
    Ok(true)
}

fn retire_asset<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
) -> Result<bool, Box<dyn Error>> {
    let Some(handle) = world
        .resource::<AssetServer>()
        .get_product_handle::<T>(reference)
    else {
        return Ok(false);
    };
    let removed = world.resource_scope(|world, mut assets: Mut<Assets<T>>| {
        world.resource_scope(|world, mut states: Mut<AssetStates>| {
            assets.remove_with_state(
                handle,
                &mut states,
                &mut world.resource_mut::<AssetEvents>(),
            )
        })
    })?;
    Ok(removed.is_some())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, thread, time::Duration};

    use nara::{
        app::{RuntimeControl, RuntimeControlRequestResult},
        render2d::{
            camera::{CameraRig2dPlugin, CameraTarget2d},
            material::SamplerDescriptor,
        },
        scene::{TilemapAsset, authoring::SceneDocument},
    };

    use crate::{
        GamePlugin, Round, RunRules,
        arena::source,
        campaign::{ARRIVAL_AUDIO, Sector},
        desktop::world::{ArenaEffects, post_process},
        scene_roles::register_scene_roles,
    };

    use super::*;

    const DECK_ATLAS: &str = "0193f100-2222-7000-8000-000000000105";
    const COURIER_IMAGE: &str = "0193f100-2222-7000-8000-000000000102";

    fn staged_project() -> io::Result<tempfile::TempDir> {
        let temporary = tempfile::tempdir()?;
        let assets_dir = temporary.path().join("assets");
        fs::create_dir(&assets_dir)?;
        for file in fs::read_dir(source::test_root().join("assets"))? {
            let file = file?;
            if file.file_type()?.is_file() {
                fs::copy(file.path(), assets_dir.join(file.file_name()))?;
            }
        }
        Ok(temporary)
    }

    fn staged_app(root: &Path, snapshot: Option<&Path>) -> Result<(App, Reload), Box<dyn Error>> {
        let (mut app, reload) = prepare_app(root, snapshot, Sector::One)?;
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP)?;
        Ok((app, reload))
    }

    fn prepare_app(
        root: &Path,
        snapshot: Option<&Path>,
        sector: Sector,
    ) -> Result<(App, Reload), Box<dyn Error>> {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless())?;
        register_scene_roles(&mut app)?;
        let mut campaign = Campaign::default();
        campaign.sector = sector;
        app.insert_resource(campaign)?;
        let watcher = AssetWatcher::new(root.join("assets"))?;
        let assets = open_development_assets(root)?;
        let project = SourceProject::new(&app)?;
        let active = sector.asset()?;
        let document = snapshot
            .map(|path| project.read_snapshot(&assets, path))
            .transpose()?;
        let prepared = document
            .as_ref()
            .map(|scene| project.cook(scene))
            .transpose()?;
        app.set_asset_source(assets.clone())?;
        if let Some(scene) = &prepared {
            switch_scene_asset_sync(app.world_mut()?, active, scene)?;
        } else {
            switch_scene_sync(app.world_mut()?, active)?;
        }
        app.add_plugins(GamePlugin)?;
        let layers = SceneLayers::capture(&project, &assets, active, document);
        let mut reload = Reload::new(root.to_owned(), project, layers, active, prepared, watcher);
        reload.trace = false;
        Ok((app, reload))
    }

    fn drive_reload_until(
        reload: &mut Reload,
        world: &mut World,
        reached: impl Fn(&Reload, &World) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reached(reload, world) {
            assert!(
                Instant::now() < deadline,
                "the reload worker did not advance"
            );
            if reload.notified() {
                reload.advance(world, Instant::now());
            }
            thread::sleep(Duration::from_millis(3));
        }
    }

    #[test]
    fn wesl_entry_and_import_edits_reload_the_existing_sprite_material()
    -> Result<(), Box<dyn Error>> {
        let temporary = staged_project()?;
        let assets = temporary.path().join("assets");
        let entry = assets.join("gate.2d.wesl");
        fs::remove_file(assets.join("gate.2d.wgsl"))?;
        let old_sidecar = assets.join("gate.2d.wgsl.meta");
        fs::write(
            entry.with_extension("wesl.meta"),
            fs::read_to_string(&old_sidecar)?.replace("nara.shader", "nara.shader-wesl"),
        )?;
        fs::remove_file(old_sidecar)?;
        fs::write(
            &entry,
            "import package::shaders::tuning::gain;\n\
             fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {\n\
                 return sampled * tint * material_parameters.color * gain() * 0.5;\n\
             }",
        )?;
        fs::create_dir(assets.join("shaders"))?;
        let module = assets.join("shaders/tuning.wesl");
        fs::write(&module, "fn gain() -> f32 { return 0.25; }")?;
        fs::write(
            module.with_extension("wesl.meta"),
            r#"AssetMeta(id: "0193a100-1111-7000-8000-000000000051", importer: "nara.shader-lib", settings: ())"#,
        )?;

        let (mut app, mut reload) = staged_app(temporary.path(), None)?;
        let material_id = "01a21a30-ef81-76a6-8eab-ca52f3bae4dc".parse()?;
        let handle = primary_handle::<SpriteMaterialBindingAsset>(app.world(), material_id)?
            .ok_or("missing WESL sprite material")?;
        let version = |world: &World| world.resource::<AssetStates>().version(handle.id());
        let shader = |world: &World| {
            world
                .resource::<Assets<SpriteMaterialBindingAsset>>()
                .get(handle)
                .expect("sprite material was not resident")
                .0
                .generation()
                .shader()
                .user_source()
                .to_owned()
        };
        let instance = app.world().resource::<SceneManager>().main_instance();
        let first_source = shader(app.world());
        assert!(first_source.contains("0.25") && first_source.contains("0.5"));
        assert!(!first_source.contains("import "));

        for (path, old, new) in [(&entry, "0.5", "0.75"), (&module, "0.25", "0.125")] {
            let previous = version(app.world());
            fs::write(path, fs::read_to_string(path)?.replace(old, new))?;
            drive_reload_until(&mut reload, app.world_mut()?, |_, world| {
                version(world) != previous
            });
            assert!(shader(app.world()).contains(new));
            assert_eq!(primary_handle(app.world(), material_id)?, Some(handle));
            assert_eq!(
                app.world().resource::<SceneManager>().main_instance(),
                instance
            );
        }

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;

            let previous = version(app.world());
            let mut locked = fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .share_mode(0)
                .open(&module)?;
            locked.write_all(b"fn gain() -> f32 { return 0.625; }")?;
            // A closed write also wakes notify while Windows holds the module's write handle.
            fs::write(&entry, fs::read(&entry)?)?;
            let error = reload
                .source
                .read_content(reload.active)
                .err()
                .ok_or("opened the locked WESL module")?;
            assert!(
                error.to_string().contains("package::shaders::tuning"),
                "{error}"
            );
            assert!(is_transient_reload_error(error.as_ref()), "{error}");
            drive_reload_until(&mut reload, app.world_mut()?, |reload, _| {
                reload.retry.is_some()
            });
            assert_eq!(version(app.world()), previous);
            drop(locked);
            drive_reload_until(&mut reload, app.world_mut()?, |_, world| {
                version(world) != previous
            });
            assert!(shader(app.world()).contains("0.625"));
        }

        let last_version = version(app.world());
        let last_shader = shader(app.world());
        fs::write(&module, "fn gain() -> f32 { return vec2f(0.5); }")?;
        drive_reload_until(&mut reload, app.world_mut()?, |reload, _| {
            reload.last_error.is_some()
        });
        assert!(
            reload
                .last_error
                .as_deref()
                .unwrap()
                .contains("shaders/tuning.wesl")
        );
        assert_eq!(version(app.world()), last_version);
        assert_eq!(shader(app.world()), last_shader);
        Ok(())
    }

    #[test]
    fn an_invalid_scene_reload_keeps_the_live_source_and_asset_versions()
    -> Result<(), Box<dyn Error>> {
        let temporary = staged_project()?;
        let assets = temporary.path().join("assets");
        let (mut app, mut reload) = staged_app(temporary.path(), None)?;
        let world = app.world();
        let source = world.resource::<RuntimeAssetSource>().clone();
        let instance = world.resource::<SceneManager>().main_instance();
        let round = world.resource::<Round>().clone();
        let material_id = "01a21a30-ef81-76a6-8eab-ca52f3bae4dc".parse()?;
        let material = primary_handle::<SpriteMaterialBindingAsset>(world, material_id)?
            .ok_or("missing material")?;
        let version = world.resource::<AssetStates>().version(material.id());

        let scene = assets.join("night-relay.scene.ron");
        fs::write(
            &scene,
            fs::read_to_string(&scene)?
                .replace("material: \"@gate_material\"", "image: \"@gate_material\""),
        )?;
        let binding = assets.join("gate.mat2d.ron");
        fs::write(
            &binding,
            fs::read_to_string(&binding)?.replace(
                "SpriteMaterial(",
                "SpriteMaterial(color: (0.5, 1.0, 1.0, 1.0),",
            ),
        )?;
        let content = reload.source.read_content(reload.active)?;
        let error = reload
            .publish(app.world_mut()?, content)
            .expect_err("accepted an invalid sprite reference");
        assert!(error.to_string().contains("SpriteSource.image"), "{error}");

        let world = app.world();
        assert_eq!(world.resource::<RuntimeAssetSource>(), &source);
        assert_eq!(
            world.resource::<AssetStates>().version(material.id()),
            version
        );
        assert_eq!(world.resource::<SceneManager>().main_instance(), instance);
        assert_eq!(world.resource::<Round>(), &round);
        Ok(())
    }

    #[test]
    fn a_conflicting_asset_claim_rejects_reload_before_mounting_the_source()
    -> Result<(), Box<dyn Error>> {
        let temporary = staged_project()?;
        let assets = temporary.path().join("assets");
        let (mut app, mut reload) = staged_app(temporary.path(), None)?;
        let source = app.world().resource::<RuntimeAssetSource>().clone();
        let id: AssetId = "0193f100-2222-7000-8000-000000000004".parse()?;
        let product = AssetProductRef::new(id.into(), ImportedProductId::PRIMARY)?;
        app.world_mut()?
            .resource_mut::<AssetServer>()
            .reserve_product::<AudioClip>(product)?;

        let original = "01a219be-557a-739e-81a5-2a8c6e88aee5";
        fs::copy(
            assets.join("power-cell.png"),
            assets.join("replacement.png"),
        )?;
        let sidecar = fs::read_to_string(assets.join("power-cell.png.meta"))?;
        fs::write(
            assets.join("replacement.png.meta"),
            sidecar.replace(original, &id.to_string()),
        )?;
        let prefab = assets.join("power-cell.prefab.ron");
        fs::write(
            &prefab,
            fs::read_to_string(&prefab)?.replace(original, &id.to_string()),
        )?;

        let content = reload.source.read_content(reload.active)?;
        let error = reload
            .publish(app.world_mut()?, content)
            .expect_err("accepted conflicting claim");
        assert!(error.to_string().contains("is claimed as"), "{error}");
        assert_eq!(app.world().resource::<RuntimeAssetSource>(), &source);
        Ok(())
    }

    #[test]
    fn an_animation_reload_with_a_missing_clip_preserves_the_resident_set()
    -> Result<(), Box<dyn Error>> {
        let temporary = staged_project()?;
        let motion = temporary.path().join("assets/courier.flipbook.ron");
        let original = fs::read_to_string(&motion)?;
        let (mut app, mut reload) = staged_app(temporary.path(), None)?;
        let id = "0193f100-2222-7000-8000-000000000101".parse()?;
        let handle = primary_handle::<SpriteAnimationSet>(app.world(), id)?
            .ok_or("missing courier animation")?;
        let source = app.world().resource::<RuntimeAssetSource>().clone();
        let version = app.world().resource::<AssetStates>().version(handle.id());
        let instance = app.world().resource::<SceneManager>().main_instance();

        for clip in ["idle", "thrust"] {
            fs::write(
                &motion,
                original.replace(&format!("\"{clip}\""), "\"different\""),
            )?;
            let content = reload.source.read_content(reload.active)?;
            let error = reload
                .publish(app.world_mut()?, content)
                .expect_err("accepted a missing clip");
            assert!(
                error
                    .to_string()
                    .contains(&format!("unknown clip {clip:?}")),
                "{error}"
            );
            assert_eq!(app.world().resource::<RuntimeAssetSource>(), &source);
            assert_eq!(
                app.world().resource::<SceneManager>().main_instance(),
                instance
            );
            assert_eq!(
                app.world().resource::<AssetStates>().version(handle.id()),
                version
            );
        }

        app.update_with_delta(Duration::ZERO)?;
        reload.trace = true;
        fs::write(&motion, original.replace("110000000", "130000000"))?;
        let content = reload.source.read_content(reload.active)?;
        reload.publish(app.world_mut()?, content)?;
        let world = app.world();
        assert_ne!(
            world.resource::<AssetStates>().version(handle.id()),
            version
        );
        assert_eq!(world.resource::<SceneManager>().main_instance(), instance);
        assert_eq!(
            reload
                .report
                .as_ref()
                .ok_or("missing sprite animation report")?
                .changes,
            ReloadChanges {
                sprite_animations: 1,
                ..Default::default()
            },
        );
        assert!(
            world
                .resource::<Assets<SpriteAnimationSet>>()
                .get(handle)
                .unwrap()
                .get("idle")
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn a_property_animation_reload_validates_prefab_targets_and_keyframe_types()
    -> Result<(), Box<dyn Error>> {
        let temporary = staged_project()?;
        let motion = temporary.path().join("assets/cell-breathe.anim.ron");
        let original = fs::read_to_string(&motion)?;
        let (mut app, mut reload) = staged_app(temporary.path(), None)?;
        let id = "0193f100-2222-7000-8000-000000000103".parse()?;
        let handle = primary_handle::<PropertyAnimationClip>(app.world(), id)?
            .ok_or("missing property animation")?;
        let source = app.world().resource::<RuntimeAssetSource>().clone();
        let instance = app.world().resource::<SceneManager>().main_instance();
        let version = app.world().resource::<AssetStates>().version(handle.id());
        let missing = "1e6a425a-7625-41a7-bf24-07d4f9208dff";
        let missing_component = r#"(
            duration_ns: 1,
            tracks: [(component: "night-relay.RunRules", path: "move_speed",
                keyframes: [(time_ns: 0, value: F32(170.0))])],
        )"#;
        let with_target = |target: &str| {
            original.replace(
                "(component:",
                &format!("(target_child: Some(\"{target}\"), component:"),
            )
        };
        for (copy, expected) in [
            (
                original.replace("path: \"scale\"", "path: \"rotation\""),
                "rotation",
            ),
            (with_target(missing), missing),
            (missing_component.to_owned(), "night-relay.RunRules"),
        ] {
            fs::write(&motion, copy)?;
            let content = reload.source.read_content(reload.active)?;
            let error = reload
                .publish(app.world_mut()?, content)
                .expect_err("accepted an invalid property track");
            assert!(error.to_string().contains(expected), "{error}");
            assert_eq!(app.world().resource::<RuntimeAssetSource>(), &source);
            assert_eq!(
                app.world().resource::<SceneManager>().main_instance(),
                instance
            );
            assert_eq!(
                app.world().resource::<AssetStates>().version(handle.id()),
                version
            );
        }

        app.update_with_delta(Duration::ZERO)?;
        reload.trace = true;
        fs::write(&motion, with_target("1e6a425a-7625-41a7-bf24-07d4f9208dfd"))?;
        let content = reload.source.read_content(reload.active)?;
        reload.publish(app.world_mut()?, content)?;
        let world = app.world();
        assert_eq!(world.resource::<SceneManager>().main_instance(), instance);
        assert_ne!(
            world.resource::<AssetStates>().version(handle.id()),
            version
        );
        assert_eq!(
            reload
                .report
                .as_ref()
                .ok_or("missing property animation report")?
                .changes,
            ReloadChanges {
                property_animations: 1,
                ..Default::default()
            },
        );
        Ok(())
    }

    #[test]
    fn an_unused_atlas_is_retired_after_a_tileset_change_or_removal() -> Result<(), Box<dyn Error>>
    {
        for remove_tileset in [false, true] {
            let temporary = staged_project()?;
            let assets = temporary.path().join("assets");
            let (mut app, mut reload) = prepare_app(temporary.path(), None, Sector::Two)?;
            let old = load_asset_sync::<ImageAsset>(app.world_mut()?, DECK_ATLAS.parse()?)?;
            app.update_with_delta(Duration::ZERO)?;
            let courier = primary_handle::<ImageAsset>(app.world(), COURIER_IMAGE.parse()?)?
                .ok_or("missing courier image")?;
            let instance = app.world().resource::<SceneManager>().main_instance();
            let courier_version = app.world().resource::<AssetStates>().version(courier.id());
            reload.trace = true;

            if remove_tileset {
                let scene = assets.join("sector-2.scene.ron");
                let schemas = nara::reflect::component_registry(app.world())
                    .ok_or("missing scene schemas")?;
                let mut document = SceneDocument::read_with(&scene, schemas.components())?;
                document.entities.retain(|row| row.name != "Arena deck");
                document.write_with(scene, schemas.components())?;
            } else {
                let tileset = assets.join("relay-deck.tileset.ron");
                fs::write(
                    &tileset,
                    fs::read_to_string(&tileset)?.replace(DECK_ATLAS, COURIER_IMAGE),
                )?;
            }
            let content = reload.source.read_content(reload.active)?;
            reload.publish(app.world_mut()?, content)?;

            let world = app.world();
            let images = world.resource::<Assets<ImageAsset>>();
            assert!(images.get(old).is_none());
            assert!(images.get(courier).is_some());
            assert_eq!(
                world.resource::<AssetStates>().version(courier.id()),
                courier_version
            );
            assert_eq!(
                world.resource::<SceneManager>().main_instance() != instance,
                remove_tileset
            );
            let report = reload.report.as_ref().ok_or("missing tileset report")?;
            assert_eq!(report.scene, remove_tileset);
            assert_eq!(
                report.changes,
                ReloadChanges {
                    images: 1,
                    tilesets: 1,
                    ..Default::default()
                },
            );
        }
        Ok(())
    }

    #[test]
    fn an_audio_only_reload_counts_sample_changes_and_keeps_equal_clips_resident()
    -> Result<(), Box<dyn Error>> {
        let temporary = staged_project()?;
        let audio = temporary.path().join("assets/arrival.wav");
        let (mut app, mut reload) = prepare_app(temporary.path(), None, Sector::Two)?;
        load_asset_sync::<ImageAsset>(app.world_mut()?, DECK_ATLAS.parse()?)?;
        app.update_with_delta(Duration::ZERO)?;
        let handle = primary_handle::<AudioClip>(app.world(), ARRIVAL_AUDIO.parse()?)?
            .ok_or("missing arrival audio")?;
        let version = app.world().resource::<AssetStates>().version(handle.id());
        let duration = app
            .world()
            .resource::<Assets<AudioClip>>()
            .get(handle)
            .ok_or("arrival audio was not loaded")?
            .duration();
        reload.trace = true;

        let content = reload.source.read_content(reload.active)?;
        reload.publish(app.world_mut()?, content)?;
        app.update_with_delta(Duration::ZERO)?;
        assert_eq!(
            app.world().resource::<AssetStates>().version(handle.id()),
            version
        );
        assert!(reload.report.is_none());

        // Change a PCM sample while keeping the fixture's format and duration.
        let mut bytes = fs::read(&audio)?;
        assert_eq!(&bytes[36..40], b"data");
        bytes[44] ^= 0x40;
        fs::write(audio, bytes)?;
        let content = reload.source.read_content(reload.active)?;
        reload.publish(app.world_mut()?, content)?;
        let world = app.world();
        assert_ne!(
            world.resource::<AssetStates>().version(handle.id()),
            version
        );
        assert_eq!(
            world
                .resource::<Assets<AudioClip>>()
                .get(handle)
                .map(AudioClip::duration),
            Some(duration)
        );
        let report = reload.report.as_ref().ok_or("missing audio report")?;
        assert!(!report.scene);
        assert_eq!(
            report.changes,
            ReloadChanges {
                audio: 1,
                ..Default::default()
            },
        );
        Ok(())
    }

    #[test]
    fn a_paused_runtime_hydrates_the_reloaded_scene_in_its_publication_frame()
    -> Result<(), Box<dyn Error>> {
        let temporary = staged_project()?;
        let scene = temporary.path().join("assets/sector-2.scene.ron");
        let (mut app, mut reload) = prepare_app(temporary.path(), None, Sector::Two)?;
        app.add_plugins((RenderPlugin::default(), Camera2dPlugin, CameraRig2dPlugin))?
            .insert_resource(DesktopPresentation::default())?
            .insert_resource(post_process())?
            .add_systems(
                CoreStage::TaskUpdate,
                dress_arena
                    .after(resolve_switch)
                    .after(SpriteSourceHydrationSet),
            )?;
        reload.trace = true;
        reload.install(&mut app)?;

        let mut runtime = RuntimeInstance::start(app)?;
        let step = FixedTime::DEFAULT_TIMESTEP;
        runtime.drive(step)?;
        assert!(matches!(
            runtime.request_control(RuntimeControl::Pause),
            RuntimeControlRequestResult::Accepted(_)
        ));
        assert_eq!(runtime.drive(Duration::ZERO)?.state(), RuntimeState::Paused);
        let instance = runtime.world().resource::<SceneManager>().main_instance();
        let round = runtime.world().resource::<Round>().clone();
        let tick = runtime.world().resource::<FixedTime>().tick();

        let edited = fs::read_to_string(&scene)?
            .replace(
                "\"nara.SpriteSource\": (size: (32.0, 32.0)",
                "\"nara.SpriteSource\": (size: (34.0, 34.0)",
            )
            .replacen("viewport_height: 390.0", "viewport_height: 404.0", 1);
        fs::write(scene, edited)?;
        // A due retry exercises the real preparation job and schedule without relying on notify.
        runtime.apply_command(|world: &mut World| {
            world.resource_mut::<Reload>().retry = Some(ReloadRetry {
                at: Instant::now(),
                attempt: 0,
            });
        })?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let applied_frame = loop {
            assert!(Instant::now() < deadline, "paused reload did not publish");
            if runtime.world().resource::<Reload>().notified() {
                let frame = runtime.drive(step)?;
                assert_eq!(frame.state(), RuntimeState::Paused);
                let status = frame.frame().ok_or("expected a paused frame")?.status;
                assert_eq!(status.fixed_steps, 0);
                if runtime.world().resource::<SceneManager>().main_instance() != instance {
                    break status.frame;
                }
            }
            thread::sleep(Duration::from_millis(3));
        };

        let world = runtime.world();
        assert_eq!(world.resource::<Round>(), &round);
        assert_eq!(world.resource::<FixedTime>().tick(), tick);
        let report = world
            .resource::<Reload>()
            .report
            .as_ref()
            .ok_or("missing scene report")?;
        assert!(report.scene);
        assert_eq!(report.applied, applied_frame);

        let effects = world.resource::<ArenaEffects>();
        let pilot = effects.pilot.ok_or("missing dressed courier")?;
        let sprite = world
            .get::<Sprite>(pilot)
            .ok_or("missing hydrated courier sprite")?;
        assert_eq!(sprite.size, Vec2::splat(34.0));
        assert!(sprite.material.image.is_some());
        assert_eq!(sprite.material.sampler, SamplerDescriptor::NEAREST_CLAMP);
        assert_eq!(
            sprite.texture_region,
            Some(TextureRegion::new(Vec2::ZERO, Vec2::new(0.5, 1.0)))
        );
        assert_eq!(
            world.get::<SpriteAnimator>(pilot).map(SpriteAnimator::clip),
            Some("idle")
        );

        let camera = effects.camera.ok_or("missing dressed camera")?;
        assert_eq!(
            world
                .get::<Camera2d>(camera)
                .map(|camera| camera.viewport_height),
            Some(404.0)
        );
        assert_eq!(
            world.get::<CameraTarget2d>(camera).map(|target| target.0),
            Some(pilot)
        );

        let manager = world.resource::<SceneManager>();
        let entities = manager
            .entities(manager.main_instance().ok_or("missing new scene")?)
            .ok_or("missing new scene entities")?;
        let tilemap = entities
            .values()
            .copied()
            .find(|&entity| world.get::<TilemapSource>(entity).is_some())
            .ok_or("missing tilemap source")?;
        assert!(
            world
                .get::<TilemapAsset>(tilemap)
                .and_then(TilemapAsset::ready)
                .is_some()
        );
        assert_eq!(
            world.get::<Tilemap>(tilemap).map(Tilemap::cell_count),
            Some(21 * 11)
        );
        assert_eq!(
            entities
                .values()
                .filter(|&&entity| world.get::<AnimationPlayer>(entity).is_some())
                .count(),
            3
        );
        runtime.finish()?;
        Ok(())
    }

    #[test]
    fn reload_keeps_the_play_snapshot_and_last_good_world() -> Result<(), Box<dyn Error>> {
        let temporary = staged_project()?;
        let assets_dir = temporary.path().join("assets");
        let scene_file = assets_dir.join("night-relay.scene.ron");
        let prefab_file = assets_dir.join("power-cell.prefab.ron");
        let material_file = assets_dir.join("gate.mat2d.ron");
        let image_file = assets_dir.join("power-cell.png");
        let image_meta_file = assets_dir.join("power-cell.png.meta");
        let scene_source = fs::read_to_string(&scene_file)?;
        let prefab_source = fs::read_to_string(&prefab_file)?;
        let material_source = fs::read_to_string(&material_file)?;
        let image_source = fs::read(&image_file)?;
        let snapshot = temporary.path().join("snapshot.scene.ron");
        fs::write(
            &snapshot,
            scene_source.replace(
                "\"night-relay.RunRules\": ()",
                "\"night-relay.RunRules\": (shield_charges: 4)",
            ),
        )?;

        let (mut app, mut reload) = staged_app(temporary.path(), Some(&snapshot))?;
        let round = app.world().resource::<Round>().clone();
        assert_eq!(round.shields(), 4);
        let image_id: AssetId = "01a219be-557a-739e-81a5-2a8c6e88aee5".parse()?;
        let material_id: AssetId = "01a21a30-ef81-76a6-8eab-ca52f3bae4dc".parse()?;
        let image_handle =
            primary_handle::<ImageAsset>(app.world(), image_id)?.ok_or("no image fixture")?;
        let material_handle =
            primary_handle::<SpriteMaterialBindingAsset>(app.world(), material_id)?
                .ok_or("no material fixture")?;
        let original_binding = app
            .world()
            .resource::<Assets<SpriteMaterialBindingAsset>>()
            .get(material_handle)
            .ok_or("no material fixture")?
            .clone();
        let original = app.world().resource::<SceneManager>().main_instance();

        fs::write(
            &scene_file,
            scene_source.replace(
                "\"night-relay.RunRules\": ()",
                "\"night-relay.RunRules\": (shield_charges: 2, move_speed: 210.0)",
            ),
        )?;
        fs::write(
            &prefab_file,
            prefab_source.replace("(15.0, 15.0)", "(16.0, 16.0)"),
        )?;
        fs::write(
            &material_file,
            material_source.replace(
                "SpriteMaterial(",
                "SpriteMaterial(color: (0.5, 1.0, 1.0, 1.0),",
            ),
        )?;
        fs::write(&image_file, b"invalid PNG")?;
        let error = reload
            .source
            .read_content(reload.active)
            .err()
            .ok_or("accepted invalid PNG")?;
        reload.finish_attempt(
            app.world_mut()?,
            Instant::now(),
            ReloadAttempt {
                index: 0,
                result: Err(ReloadFailure {
                    message: error.to_string(),
                    transient: is_transient_reload_error(error.as_ref()),
                }),
            },
        );
        assert!(reload.retry.is_none());
        assert!(
            reload
                .last_error
                .as_ref()
                .is_some_and(|error| error.contains(&image_id.to_string()))
        );
        assert_eq!(
            app.world().resource::<SceneManager>().main_instance(),
            original
        );
        assert_eq!(app.world().resource::<Round>(), &round);
        assert_eq!(
            app.world()
                .resource::<Assets<SpriteMaterialBindingAsset>>()
                .get(material_handle),
            Some(&original_binding),
        );

        fs::write(&image_file, image_source)?;
        let image_meta = fs::read_to_string(&image_meta_file)?;
        fs::write(
            &image_meta_file,
            image_meta.replace("settings: ()", "settings: (srgb: false)"),
        )?;
        let content = reload.source.read_content(reload.active)?;
        reload.publish(app.world_mut()?, content)?;
        app.update_with_delta(std::time::Duration::ZERO)?;
        assert_eq!(app.world().resource::<Round>(), &round);
        assert_eq!(
            primary_handle::<ImageAsset>(app.world(), image_id)?,
            Some(image_handle)
        );
        let binding = app
            .world()
            .resource::<Assets<SpriteMaterialBindingAsset>>()
            .get(material_handle);
        assert_ne!(binding, Some(&original_binding));
        let shader = app
            .world()
            .get_resource::<RuntimeAssetSource>()
            .unwrap()
            .backend()
            .resolve_path(&nara::asset::AssetPath::new("gate.2d.wgsl")?)
            .unwrap();
        assert_eq!(
            app.world()
                .resource::<AssetStates>()
                .state(material_handle.id())
                .unwrap()
                .dependencies(),
            &[nara::asset::AssetProductRef::primary(shader)]
        );
        let image = app
            .world()
            .resource::<Assets<ImageAsset>>()
            .get(image_handle)
            .ok_or("missing image")?;
        assert_eq!(image.color_space(), ImageColorSpace::Linear);
        let world = app.world_mut()?;
        let rules = world.query::<&RunRules>().single(world)?;
        assert_eq!(rules.shield_charges, 4);
        assert_eq!(rules.move_speed, 210.0);
        assert_eq!(
            world
                .query::<&Sprite>()
                .iter(world)
                .filter(|sprite| sprite.material.image == Some(image_handle)
                    && sprite.size == Vec2::splat(16.0))
                .count(),
            3,
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn a_split_same_id_rename_and_locked_prefab_keep_the_triggered_revision()
    -> Result<(), Box<dyn Error>> {
        use std::os::windows::fs::OpenOptionsExt;

        use nara::scene::components::SpriteSource;

        let temporary = staged_project()?;
        let assets_dir = temporary.path().join("assets");
        let (mut app, mut reload) = staged_app(temporary.path(), None)?;
        let original = app.world().resource::<SceneManager>().main_instance();

        let old = assets_dir.join("power-cell.prefab.ron");
        let moved = assets_dir.join("moved.prefab.ron");
        fs::rename(old, &moved)?;
        drive_reload_until(&mut reload, app.world_mut()?, |reload, _| {
            reload.retry.is_some()
        });
        let pending = reload.retry.ok_or("incomplete pair was not retried")?;
        assert_eq!(pending.attempt, 1);
        assert_eq!(
            app.world().resource::<SceneManager>().main_instance(),
            original
        );

        fs::write(
            &moved,
            fs::read_to_string(&moved)?.replace("(15.0, 15.0)", "(17.0, 17.0)"),
        )?;
        fs::rename(
            assets_dir.join("power-cell.prefab.ron.meta"),
            assets_dir.join("moved.prefab.ron.meta"),
        )?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&moved)?;
        let error = reload
            .source
            .read_content(reload.active)
            .err()
            .ok_or("the prefab remained readable while exclusively held")?;
        assert!(is_transient_reload_error(error.as_ref()), "{error}");
        assert!(
            error
                .to_string()
                .contains("01a219be-557a-7c47-82c3-84a2b7f7894c")
        );
        drive_reload_until(&mut reload, app.world_mut()?, |reload, _| {
            reload.retry.is_some_and(|retry| retry.at != pending.at)
        });
        assert_eq!(
            app.world().resource::<SceneManager>().main_instance(),
            original
        );
        drop(lock);

        drive_reload_until(&mut reload, app.world_mut()?, |reload, _| {
            reload.retry.is_none()
        });
        let world = app.world_mut()?;
        assert_ne!(world.resource::<SceneManager>().main_instance(), original);
        assert_eq!(
            world
                .query::<&SpriteSource>()
                .iter(world)
                .filter(|sprite| sprite.image.is_some() && sprite.size == Vec2::splat(17.0))
                .count(),
            3,
        );
        Ok(())
    }
}
