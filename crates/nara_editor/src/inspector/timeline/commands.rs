//! Timeline navigation, selection and editor commands.
use super::*;

impl InspectorPanel {
    pub(crate) const KEY_DRAG_KIND: i64 = 0x4E41_524B;

    pub(crate) fn timeline_view_command(action: &str) -> bool {
        matches!(
            action,
            "in" | "out" | "pan_left" | "pan_right" | "fit" | "solo" | "multi" | "snap"
        )
    }

    pub(crate) fn zoom_timeline(&mut self, content_x: f32, dy: f32) -> bool {
        // The track header occupies 172 dp and the diamond centre is inset 8 dp.
        let x = content_x - 180.;
        let view = &mut self.transport.view;
        if !(0.0..=view.width() as f32).contains(&x) {
            return false;
        }
        let before = *view;
        let factor = (-f64::from(dy) * 0.002).exp().clamp(0.5, 2.);
        view.zoom_at(x, factor).is_ok() && *view != before
    }

    pub fn move_timeline_key(&mut self, handle: u64, local_x: f32, ws: &mut Workspace) {
        let t = &mut self.transport;
        let Some(editor) = &mut self.animation.editor else {
            return;
        };
        let Some(track_index) = editor.selected_track_index() else {
            return;
        };
        if self.animation.selection != ws.selected_asset || handle == 0 {
            return;
        }
        let Some(key_index) = editor.selected_key_index(handle - 1) else {
            return;
        };
        if !local_x.is_finite() {
            return;
        }
        let fraction = t.view.fraction(f64::from(local_x) - 8.);
        let target = editor.clip().duration().mul_f64(fraction);
        t.playing = false;
        t.cancelled = false;
        self.animation.refresh = true;
        self.animation.error.clear();
        let result = t.grid.snap(target).and_then(|time| {
            editor.apply(Cmd::MoveTo {
                track_index,
                key_index,
                time: time.min(editor.clip().duration()),
            })
        });
        if let Err(error) = result {
            self.animation.error = error.to_string();
            ws.warn(&self.animation.error);
        }
    }

    pub fn timeline_command(&mut self, action: &str, store: &mut DataStore, ws: &mut Workspace) {
        if let Err(error) = self.run_timeline_command(action, store, ws) {
            self.animation.error = error.to_string();
            ws.warn(format!("Timeline: {error}"));
        }
    }
    pub(super) fn run_timeline_command(
        &mut self,
        action: &str,
        store: &mut DataStore,
        ws: &mut Workspace,
    ) -> anyhow::Result<()> {
        let t = &mut self.transport;
        if t.source != ws.selected_asset {
            return Ok(());
        }
        if matches!(action, "cancel" | "revert") {
            t.cancelled = true;
            t.playing = false;
            if action == "cancel" {
                return Ok(());
            }
        } else if !Self::timeline_view_command(action) && !matches!(action, "save" | "loop") {
            t.cancelled = false;
        }
        match action {
            "play" if !t.playing => {
                if let Some(clip) = self
                    .flipbook
                    .editor
                    .as_ref()
                    .and_then(|editor| editor.selected_clip())
                    && t.elapsed >= clip.period().saturating_sub(Duration::from_nanos(1))
                {
                    t.seek_frame(Duration::ZERO);
                } else if t.cursor >= t.duration && !t.ping_pong {
                    t.cursor = 0.;
                }
                t.playing = t.duration > 0.;
                return Ok(());
            }
            "loop" => t.looping = !t.looping,
            "in" | "out" => {
                let anchor = t.x(t.cursor) as f32;
                t.view
                    .zoom_at(anchor, if action == "in" { 1.25 } else { 0.8 })?;
            }
            "pan_left" | "pan_right" => {
                t.view
                    .pan(if action == "pan_left" { -120. } else { 120. })?
            }
            "fit" => t.view = TimelineView::default(),
            "snap" => {
                t.grid = match t.grid {
                    FrameGrid::Free => FrameGrid::Fps24,
                    FrameGrid::Fps24 => FrameGrid::Fps30,
                    FrameGrid::Fps30 => FrameGrid::Fps60,
                    FrameGrid::Fps60 => FrameGrid::Free,
                }
            }
            "multi" => t.multi = !t.multi,
            "solo" => t.solo = !t.solo,
            _ => return self.edit_timeline(action, store, ws),
        }
        Ok(())
    }

    fn edit_timeline(
        &mut self,
        action: &str,
        store: &mut DataStore,
        ws: &mut Workspace,
    ) -> anyhow::Result<()> {
        let t = &mut self.transport;
        t.playing = false;
        if let Some(editor) = &mut self.animation.editor {
            self.animation.refresh = true;
            if action == "play" {
                return Ok(());
            }
            self.animation.error.clear();
            if let Some((track, key)) = action.split_once(':') {
                let index = track.parse()?;
                if key.is_empty() {
                    editor.apply(Cmd::SelectTrack(index))?;
                } else {
                    let id = key.parse()?;
                    editor.select_key(index, id, t.multi)?;
                    t.selected = editor.selected_key_index(id);
                    t.cursor = millis(editor.playhead());
                }
                return Ok(());
            }
            let input = matches!(action, "scrub" | "move" | "add" | "value");
            let command = match action {
                "nudge_left" | "nudge_right" => Cmd::EditSelection(KeySelectionEdit::Nudge {
                    grid: t.grid,
                    forward: action == "nudge_right",
                }),
                "duplicate_selected" => Cmd::EditSelection(KeySelectionEdit::Duplicate(t.grid)),
                "remove" if editor.selected_key_count() > 0 => {
                    Cmd::EditSelection(KeySelectionEdit::Delete)
                }
                "prev" | "next" => Cmd::SetPlayhead(t.grid.adjacent_frame(
                    t.cursor_time(),
                    editor.clip().duration(),
                    action == "next",
                )),
                _ if input => t.input_command(action, editor, store)?,
                _ => {
                    let payload = t
                        .selected
                        .map(|_| tick(editor.playhead()).as_i64().to_string());
                    let action = if action == "remove" {
                        "remove_key"
                    } else {
                        action
                    };
                    self.edit_animation(action, payload.as_deref(), store, ws);
                    return Ok(());
                }
            };
            editor.apply(command)?;
            t.cursor = millis(editor.playhead());
            if !t.multi && matches!(action, "scrub" | "add" | "prev" | "next") {
                editor.clear_key_selection();
            }
            if input || matches!(action, "prev" | "next") {
                t.returning = false;
            }
            if input {
                set_str(store, "nara.anim.time_input", "");
                set_str(store, "nara.anim.value_input", "");
            }
        } else if let Some(editor) = &mut self.flipbook.editor {
            let mut seek = match action {
                "clip" => {
                    self.flipbook.cycle_clip()?;
                    return Ok(());
                }
                "prev" | "next" => Some(t.flipbook_step(action == "next")),
                _ => None,
            };
            if let Some((_, key)) = action.split_once(':')
                && !key.is_empty()
            {
                seek = t.frames.get(key.parse::<usize>()?).copied();
            }
            if let Some(time) = seek {
                t.seek_frame(time);
                return Ok(());
            }
            if matches!(action, "add" | "remove") {
                if t.frames.is_empty() {
                    return Ok(());
                }
                let frame = t.frame();
                let clip = editor.selected_clip_name().unwrap_or_default().to_owned();
                self.flipbook.refresh = true;
                editor.apply(if action == "add" {
                    FlipbookCommand::DuplicateFrame { clip, frame }
                } else {
                    FlipbookCommand::DeleteFrame { clip, frame }
                })?;
            } else {
                self.edit_flipbook(action, ws);
            }
        }
        Ok(())
    }
}

impl Transport {
    fn input_command(
        &self,
        action: &str,
        editor: &nara_editor_core::AnimationTimelineSession,
        store: &DataStore,
    ) -> anyhow::Result<Cmd> {
        use crate::panels::get_str;
        let track_index = editor.selected_track_index().unwrap_or_default();
        let time = get_str(store, "nara.anim.time_input")
            .unwrap_or_default()
            .trim();
        let time = self.grid.snap(if time.is_empty() || action == "value" {
            editor.playhead()
        } else {
            Duration::from_millis(time.parse()?)
        })?;
        match action {
            "scrub" => Ok(Cmd::SetPlayhead(time)),
            "add" => Ok(Cmd::InsertAt { track_index, time }),
            _ => {
                let key_index = editor
                    .selected_key_index(tick(editor.playhead()).as_i64() as u64)
                    .ok_or_else(|| anyhow::anyhow!("Select a keyframe"))?;
                if action == "move" {
                    return Ok(Cmd::MoveTo {
                        track_index,
                        key_index,
                        time,
                    });
                }
                let template = &editor.clip().tracks()[track_index].keyframes()[key_index].value;
                let input = get_str(store, "nara.anim.value_input").unwrap_or_default();
                Ok(Cmd::SetKeyValue {
                    track_index,
                    key_index,
                    value: animation::parse_value(template, input)?,
                })
            }
        }
    }
}
