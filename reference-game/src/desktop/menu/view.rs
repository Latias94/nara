use std::cell::Ref;

use nara::{
    ecs::{World, bevy_ecs::error::Result as SystemResult},
    render_core::RenderTarget,
    ui::{Ui, UiDocument, UiId, UiSurfaceMode, UiValue, data::DataStore, parse_blueprint},
};

use crate::desktop::settings::{BindingSlot, Settings};

#[cfg(test)]
use nara::ui::core::{NodeId, UiTree};

mod input;
mod settings;
#[cfg(test)]
mod tests;

const MENU: &str = include_str!("view/menu.fret");
const SECTOR_PATH: &str = "menu.sector";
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
        let mut document = UiDocument::new(parse_blueprint(MENU)?, page.template())?;
        document.set_input_handler(input::dispatch);
        if page == Page::Settings {
            settings::sync(&mut document, settings, None);
        }
        let data = document.data_mut();
        set(data, "menu.note", UiValue::Str(note.into()));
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

    pub(in crate::desktop) fn document<'a>(&self, world: &'a World) -> Option<Ref<'a, UiDocument>> {
        world.get_non_send::<Ui>()?.document(self.id)
    }

    #[cfg(test)]
    fn node(&self, world: &World, authored_id: &str) -> Option<NodeId> {
        let document = self.document(world)?;
        find_node(document.tree(), document.root(), authored_id)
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

    #[cfg(any(test, target_arch = "wasm32"))]
    pub(super) fn sync_title_unlock(&self, world: &mut World, unlocked: bool) {
        if let Some(mut document) = world.non_send_mut::<Ui>().document_mut(self.id) {
            set(document.data_mut(), UNLOCKED_PATH, UiValue::Bool(unlocked));
        }
    }

    pub(super) fn sync(
        &self,
        world: &mut World,
        settings: &Settings,
        note: &str,
        capture: Option<BindingSlot>,
    ) -> SystemResult {
        let mut ui = world.non_send_mut::<Ui>();
        let Some(mut document) = ui.document_mut(self.id) else {
            return Ok(());
        };
        set(document.data_mut(), "menu.note", UiValue::Str(note.into()));
        if self.page == Page::Settings {
            settings::sync(&mut document, settings, capture);
        }
        Ok(())
    }
}

#[cfg(test)]
fn find_node(tree: &UiTree, parent: NodeId, authored_id: &str) -> Option<NodeId> {
    if tree.key(parent) == Some(authored_id) {
        return Some(parent);
    }
    tree.children(parent)
        .iter()
        .find_map(|&child| find_node(tree, child, authored_id))
}

fn set(data: &mut DataStore, name: &str, value: UiValue) {
    let path = data.path(name);
    let _ = data.set(path, value);
}

fn value<'a>(data: &'a DataStore, name: &str) -> Option<&'a UiValue> {
    data.find_path(name).and_then(|path| data.get(path))
}
