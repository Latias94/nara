use std::{cell::RefCell, error::Error, path::PathBuf, rc::Rc, sync::Arc};

use nara::{
    asset::model::{Material3dAsset, Material3dDescriptor},
    ecs::{With, bevy_ecs::message::MessageReader},
    input::INPUT_PLUGIN_ID,
    prelude::*,
    render_core::{RENDER_PLUGIN_ID, graph::PassId},
    render_wgpu::RenderPassRegistry,
    render3d::geometry,
    window::WindowId,
};

mod gpu_probe;
mod hud;
mod input;
mod overlay;
mod probe;

use hud::Hud;
use overlay::{FretFrameWork, Overlay};

pub(crate) type BridgeResult<T> = Result<T, Box<dyn Error>>;
pub(crate) type SharedUi = Rc<RefCell<BridgeUi>>;

pub(crate) struct BridgeUi {
    pub(crate) hud: Hud,
    pub(crate) presented: Option<PresentedFrame>,
    last_work: FretFrameWork,
}

#[derive(Clone, Copy)]
pub(crate) struct PresentedFrame {
    pub(crate) window: WindowId,
    pub(crate) frame_index: u64,
    pub(crate) work: FretFrameWork,
}

struct FretBridge {
    source: Option<PathBuf>,
    target: RenderTarget,
}

const BRIDGE_ID: PluginId = PluginId::new("example.fret-bridge");
const INITIAL_WINDOW_SIZE: [u32; 2] = [960, 640];

impl Plugin for FretBridge {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration =
            PluginDeclaration::new(BRIDGE_ID, PluginCategory::Runtime)
                .requires_plugins(&[INPUT_PLUGIN_ID, RENDER_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        let hud = Hud::new(self.source.clone()).map_err(setup_error)?;
        let ui = Rc::new(RefCell::new(BridgeUi {
            hud,
            presented: None,
            last_work: FretFrameWork::default(),
        }));
        input::install(app)?;
        let world = app.world_mut()?;
        world.insert_non_send(ui.clone());
        world.init_non_send::<RenderPassRegistry>();
        world
            .non_send_mut::<RenderPassRegistry>()
            .register_overlay(PassId("fret.hud"), Overlay::new(ui, self.target))
            .map_err(setup_error)?;
        Ok(())
    }
}

fn setup_error(error: impl std::fmt::Display) -> PluginError {
    PluginError::SetupFailed {
        plugin: BRIDGE_ID,
        message: error.to_string(),
    }
}

fn main() -> BridgeResult<()> {
    let mut args = std::env::args_os().skip(1);
    let mut menu = false;
    let mut verify_window = false;
    let mut source = None;
    while let Some(argument) = args.next() {
        match argument.to_str() {
            Some("--verify-gpu") => return gpu_probe::verify(),
            Some("--verify-window") => verify_window = true,
            Some("--menu") => menu = true,
            Some("--template") => {
                source = Some(PathBuf::from(
                    args.next().ok_or("missing .fret template path")?,
                ))
            }
            _ => return Err(format!("unknown argument {argument:?}").into()),
        }
    }

    let mut app = App::new();
    let process_owned_gamepad = !verify_window && cfg!(feature = "native-devices");
    let [width, height] = INITIAL_WINDOW_SIZE;
    let plugins = DefaultPlugins::new("Fret on Nara").with_window_size(width, height);
    let plugins = if verify_window || process_owned_gamepad {
        plugins.without_gamepad()
    } else {
        plugins
    };
    let plugins = plugins.build();
    #[cfg(feature = "stock-ui")]
    let plugins = plugins.disable::<nara::ui::UiPlugin>();
    app.add_plugins(plugins)?;
    #[cfg(all(
        feature = "native-devices",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    if process_owned_gamepad {
        app.add_plugin(nara::input::GamepadPlugin::process_owned(true))?;
    }
    app.add_plugin(FretBridge {
        source,
        target: RenderTarget::Window(WindowId::PRIMARY),
    })?;
    #[cfg(feature = "stock-ui")]
    assert!(!app.has_plugin(nara::ui::UI_PLUGIN_ID));

    if !menu {
        setup_scene(app.world_mut()?, RenderTarget::PrimaryWindow)?;
        app.add_systems(Update, react_to_hud)?;
    }
    if verify_window {
        probe::window(&mut app)?;
    }
    if app.run()? != AppExit::Success && verify_window {
        return Err("the Fret window did not finish its verification run".into());
    }
    Ok(())
}

fn setup_scene(world: &mut World, target: RenderTarget) -> BridgeResult<Entity> {
    let camera = world
        .spawn((
            Camera3d {
                target,
                clear_color: Some(Color::BLACK),
                msaa: MsaaSamples::X4,
                ..Default::default()
            },
            Transform3d::from_translation(Vec3::new(0.0, 0.0, 3.7)),
            Skybox {
                procedural: Some(ProceduralSky {
                    zenith: Color::rgb(0.03, 0.06, 0.17),
                    horizon: Color::rgb(0.09, 0.12, 0.22),
                    ground: Color::rgb(0.17, 0.12, 0.09),
                }),
                ..Default::default()
            },
        ))
        .id();
    world.spawn((
        HudModel,
        Mesh3d(geometry::cuboid(Vec3::splat(1.35))?),
        StandardMaterial(Arc::new(Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.23, 0.6, 0.93),
            metallic: 0.6,
            roughness: 0.26,
            ..Default::default()
        })?)),
        Transform3d {
            translation: Vec3::new(0.67, 0.0, 0.0),
            rotation: initial_rotation(),
            ..Default::default()
        },
    ));
    world.spawn((
        DirectionalLight {
            intensity: 3.5,
            ..Default::default()
        },
        Transform3d {
            rotation: Quat::from_rotation_x(-0.7) * Quat::from_rotation_y(-0.6),
            ..Default::default()
        },
    ));
    Ok(camera)
}

#[derive(Component)]
struct HudModel;

fn initial_rotation() -> Quat {
    Quat::from_rotation_y(0.65) * Quat::from_rotation_x(0.3)
}

fn react_to_hud(
    mut actions: MessageReader<input::FretUiAction>,
    mut models: Query<&mut Transform3d, With<HudModel>>,
) {
    let Ok(mut model) = models.single_mut() else {
        return;
    };
    for action in actions.read() {
        match action.name.as_deref() {
            Some("hud.pulse") => model.rotation = Quat::from_rotation_y(0.36) * model.rotation,
            Some("hud.reset") => model.rotation = initial_rotation(),
            _ => {}
        }
    }
}
