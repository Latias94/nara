use std::ops::Deref;

use nara::{
    ecs::{World, bevy_ecs::error::Result as SystemResult},
    render_core::RenderTarget,
    ui::{
        FretAction, FretHostBindings, Ui, UiDocument, UiId, UiSurfaceMode, UiValue,
        base::WriteOutcome, data::DataStore,
    },
};

use crate::desktop::settings::{BindingSlot, Prompts, Settings};
use nara::input::{ActionMaps, ActiveInputDevice};

#[cfg(test)]
use nara::ui::core::NodeId;

mod input;
mod settings;
#[cfg(test)]
mod tests;

// Rebuild with the nara_ui example `rebuild_fretb -- --write`.
const MENU: &[u8] = include_bytes!("view/menu.fretb");
pub(super) const SECTOR_PATH: &str = "menu.sector";
const UNLOCKED_PATH: &str = "menu.unlocked";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Page {
    Title,
    Paused,
    Settings,
    Result { cleared: bool },
}

impl Page {
    const fn template(self) -> &'static str {
        match self {
            Self::Title => "Title",
            Self::Paused => "Paused",
            Self::Settings => "Settings",
            Self::Result { .. } => "Result",
        }
    }
}

pub(super) use settings::SettingControl;
pub(super) use settings::{VolumeSetting, volume_gain};

pub(in crate::desktop) struct View {
    id: UiId,
    page: Page,
}

impl View {
    pub(super) fn mount(
        world: &mut World,
        page: Page,
        settings: &Settings,
        unlocked: bool,
        selected: usize,
        note: &str,
    ) -> SystemResult<Self> {
        let mut document = Self::build(page, settings, unlocked, selected, note)?;
        if page == Page::Settings {
            crate::desktop::fonts::register(world, &mut document);
        }
        // Retry is conditional and Continue starts disabled. Resolve those bindings before
        // the coordinator validates focus, even before the first window presentation.
        if matches!(page, Page::Title | Page::Result { .. }) {
            let (w, h) = crate::WINDOW_SIZE;
            document.prepare(
                nara::ui::core::layout::ViewportMetrics::new([w as f32, h as f32]),
                1.0,
                0.0,
            )?;
        }
        let id = world.non_send_mut::<Ui>().mount(
            document,
            UiSurfaceMode::ScreenOverlay {
                target: RenderTarget::PrimaryWindow,
            },
        );
        Ok(Self { id, page })
    }

    fn build(
        page: Page,
        settings: &Settings,
        unlocked: bool,
        selected: usize,
        note: &str,
    ) -> SystemResult<UiDocument> {
        let mut document = UiDocument::from_fretb_with_bindings(
            MENU,
            page.template(),
            FretHostBindings {
                externs: [
                    "menu.note",
                    "menu.save_notice",
                    "menu.retry_available",
                    "settings.quality",
                    "menu.unlocked",
                    "menu.sector",
                    "menu.cleared",
                    "settings.master",
                    "settings.sfx",
                    "settings.master_preview",
                    "settings.sfx_preview",
                    "settings.muted",
                    "settings.window_mode",
                    "settings.bloom",
                    "settings.shake",
                    "settings.rumble",
                    "settings.intensity",
                    "settings.reduce_motion",
                    "settings.east_confirm",
                    "settings.preview",
                    "settings.callsign",
                    "bindings.up_keyboard",
                    "bindings.up_gamepad",
                    "bindings.down_keyboard",
                    "bindings.down_gamepad",
                    "bindings.left_keyboard",
                    "bindings.left_gamepad",
                    "bindings.right_keyboard",
                    "bindings.right_gamepad",
                    "bindings.restart_keyboard",
                    "bindings.restart_gamepad",
                    "bindings.pause_keyboard",
                    "bindings.pause_gamepad",
                ]
                .map(String::from)
                .into(),
                actions: [
                    "back",
                    "callsign-submit",
                    "continue",
                    "launch-sector",
                    "menu-confirm",
                    "new-run",
                    "quit",
                    "rebind-down-gamepad",
                    "rebind-down-keyboard",
                    "rebind-left-gamepad",
                    "rebind-left-keyboard",
                    "rebind-pause-gamepad",
                    "rebind-pause-keyboard",
                    "rebind-restart-gamepad",
                    "rebind-restart-keyboard",
                    "rebind-right-gamepad",
                    "rebind-right-keyboard",
                    "rebind-up-gamepad",
                    "rebind-up-keyboard",
                    "reset-defaults",
                    "resume",
                    "retry",
                    "retry-save",
                    "settings",
                    "title",
                ]
                .map(String::from)
                .into(),
                ..Default::default()
            },
        )?;
        document.set_control_input_handler(input::dispatch);
        let data = document.data_mut();
        if page == Page::Settings {
            let maps = ActionMaps::new(settings.action_map()?);
            settings::sync(
                data,
                settings,
                None,
                settings::labels(&Prompts::new(
                    &maps,
                    &ActiveInputDevice::default(),
                    None,
                    None,
                )),
            );
        }
        set(data, "menu.note", UiValue::Str(note.into()));
        set(data, "menu.save_notice", UiValue::Str("".into()));
        set(data, "menu.retry_available", UiValue::Bool(false));
        match page {
            Page::Title => {
                set(data, UNLOCKED_PATH, UiValue::Bool(unlocked));
                set(
                    data,
                    SECTOR_PATH,
                    UiValue::I64(i64::from(unlocked && selected > 0)),
                );
            }
            Page::Result { cleared } => set(data, "menu.cleared", UiValue::Bool(cleared)),
            Page::Paused | Page::Settings => {}
        }
        Ok(document)
    }

    pub(in crate::desktop) const fn id(&self) -> UiId {
        self.id
    }

    pub(super) fn unmount(self, world: &mut World) {
        drop(world.non_send_mut::<Ui>().unmount(self.id));
    }

    pub(in crate::desktop) fn document<'a>(
        &self,
        world: &'a World,
    ) -> Option<impl Deref<Target = UiDocument> + 'a> {
        world.get_non_send::<Ui>()?.document(self.id)
    }

    #[cfg(test)]
    fn node(&self, world: &World, authored_id: &str) -> Option<NodeId> {
        let document = self.document(world)?;
        document.tree().find_by_key(document.root(), authored_id)
    }

    pub(super) fn setting(&self, name: &str) -> Option<SettingControl> {
        (self.page == Page::Settings).then(|| SettingControl::from_path(name))?
    }

    pub(super) fn binding(&self, name: &str) -> Option<BindingSlot> {
        (self.page == Page::Settings).then(|| settings::binding_slot(name))?
    }

    pub(super) fn selected_sector(&self, world: &World) -> usize {
        self.document(world).map_or(0, |document| {
            usize::from(matches!(
                value(document.data(), SECTOR_PATH),
                Some(UiValue::I64(1))
            ))
        })
    }

    pub(super) fn sync_title_unlock(&self, world: &mut World, unlocked: bool) {
        if let Some(mut document) = world.non_send_mut::<Ui>().document_mut(self.id) {
            let data = document.data_mut();
            set(data, UNLOCKED_PATH, UiValue::Bool(unlocked));
            if !unlocked {
                set(data, SECTOR_PATH, UiValue::I64(0));
            }
        }
    }

    pub(super) fn accept_write(
        &self,
        world: &mut World,
        proposal: &FretAction,
        path: &str,
        canonical: UiValue,
    ) {
        if let Some(mut document) = world.non_send_mut::<Ui>().document_mut(self.id) {
            publish_write(&mut document, proposal, path, canonical);
        }
    }

    pub(super) fn set_volume_preview(
        &self,
        world: &mut World,
        volume: VolumeSetting,
        gain: Option<f32>,
    ) {
        if let Some(mut document) = world.non_send_mut::<Ui>().document_mut(self.id) {
            set(
                document.data_mut(),
                volume.preview_path(),
                gain.map_or(UiValue::Null, |gain| UiValue::F64(gain.into())),
            );
        }
    }

    pub(super) fn sync(
        &self,
        world: &mut World,
        settings: &Settings,
        note: &str,
        capture: Option<BindingSlot>,
    ) -> SystemResult {
        let fallback;
        let active = ActiveInputDevice::default();
        let prompts = if let Some(live) = Prompts::from_world(world) {
            live
        } else {
            fallback = ActionMaps::new(settings.action_map()?);
            Prompts::new(&fallback, &active, None, None)
        };
        let labels = settings::labels(&prompts);
        let warnings = world.get_resource::<crate::desktop::storage::SaveWarnings>();
        let message = warnings.map_or_else(String::new, |w| w.message());
        let retry = warnings.is_some_and(|w| w.can_retry());
        let mut ui = world.non_send_mut::<Ui>();
        let Some(mut document) = ui.document_mut(self.id) else {
            return Ok(());
        };
        if !retry
            && document
                .tree()
                .focused()
                .is_some_and(|node| document.tree().key(node) == Some("retry-save"))
        {
            let fallback = match self.page {
                Page::Title => "new-run",
                Page::Settings => "back",
                Page::Paused => "resume",
                Page::Result { .. } => "title",
            };
            let target = document.tree().find_by_key(document.root(), fallback);
            document.set_focus(target);
        }
        let data = document.data_mut();
        set(data, "menu.note", UiValue::Str(note.into()));
        set(data, "menu.save_notice", UiValue::Str(message.into()));
        set(data, "menu.retry_available", UiValue::Bool(retry));
        if self.page == Page::Settings {
            settings::sync(data, settings, capture, labels);
        }
        Ok(())
    }
}

fn publish_write(document: &mut UiDocument, proposal: &FretAction, name: &str, canonical: UiValue) {
    let data = document.data_mut();
    let path = data.path(name);
    let _ = data.set(path, canonical.clone());
    if let Some(revision) = data.revision(path) {
        let _ = document.acknowledge_control_write(
            proposal,
            WriteOutcome::Accepted {
                canonical,
                revision,
            },
        );
    }
}

fn set(data: &mut DataStore, name: &str, value: UiValue) {
    let path = data.path(name);
    let _ = data.set(path, value);
}

fn value<'a>(data: &'a DataStore, name: &str) -> Option<&'a UiValue> {
    data.find_path(name).and_then(|path| data.get(path))
}

#[cfg(all(test, feature = "hot-reload"))]
#[test]
fn menu_bundle_matches_its_source() {
    let source = include_str!("view/menu.fret").replace("\r\n", "\n");
    let module = nara::ui::parse_blueprint(&source)
        .unwrap()
        .compile(&[])
        .unwrap();
    assert_eq!(module.fretb_bytes(), Some(MENU));
}
