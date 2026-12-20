//! Undoable graph edits and transport bindings shared by native and headless hosts.
use AnimationGraphError::{self as Error, InvalidGraph};
pub use nara_animation::{
    MAX_PROPERTY_ANIMATION_SOURCE_BYTES, PropertyAnimationClip,
    graph::{
        AnimCondition, AnimParam, AnimationGraphError, EditableAnimationGraph, EditableNode,
        EditableStateMachine, MAX_ANIMATION_GRAPH_SOURCE_BYTES, StateEditId, preview::*,
    },
};
use nara_core::Vec2;
use std::time::Duration;

/// Select nested nodes by stable state ID, layer branch or authored sample index.
#[derive(Clone, Copy, Debug)]
pub enum GraphBranch {
    State(StateEditId),
    Base,
    Layer,
    Sample(usize),
}
#[derive(Clone, Debug)]
pub enum GraphEdit {
    Reorder(Vec<StateEditId>),
    Transition {
        index: usize,
        target: StateEditId,
        crossfade: Duration,
    },
    Conditions {
        index: usize,
        conditions: Vec<AnimCondition>,
    },
    Blend1D {
        sample: usize,
        position: f32,
    },
    Blend2D {
        sample: usize,
        position: Vec2,
    },
}
fn resolve<'a>(
    mut node: &'a mut EditableNode,
    path: &[GraphBranch],
) -> Result<&'a mut EditableNode, Error> {
    for branch in path {
        node = match (node, branch) {
            (EditableNode::StateMachine(m), GraphBranch::State(id)) => {
                &mut m
                    .states
                    .iter_mut()
                    .find(|s| s.id == *id)
                    .ok_or(InvalidGraph("unknown state"))?
                    .node
            }
            (EditableNode::AddLayer { base, .. }, GraphBranch::Base) => base,
            (EditableNode::AddLayer { layer, .. }, GraphBranch::Layer) => layer,
            (EditableNode::Blend1D { samples, .. }, GraphBranch::Sample(i)) => {
                &mut samples.get_mut(*i).ok_or(InvalidGraph("unknown sample"))?.1
            }
            (EditableNode::Blend2D { samples, .. }, GraphBranch::Sample(i)) => {
                &mut samples.get_mut(*i).ok_or(InvalidGraph("unknown sample"))?.1
            }
            _ => return Err(InvalidGraph("invalid graph path")),
        };
    }
    Ok(node)
}
impl GraphEdit {
    fn apply(self, node: &mut EditableNode) -> Result<(), Error> {
        match (node, self) {
            (EditableNode::StateMachine(m), Self::Reorder(order)) => m.reorder(&order)?,
            (
                EditableNode::StateMachine(m),
                Self::Transition {
                    index,
                    target,
                    crossfade,
                },
            ) => {
                let rule = m
                    .transitions
                    .get_mut(index)
                    .ok_or(InvalidGraph("unknown transition"))?;
                rule.to = target;
                rule.crossfade = crossfade;
            }
            (EditableNode::StateMachine(m), Self::Conditions { index, conditions }) => {
                m.transitions
                    .get_mut(index)
                    .ok_or(InvalidGraph("unknown transition"))?
                    .conditions = conditions
            }
            (EditableNode::Blend1D { samples, .. }, Self::Blend1D { sample, position }) => {
                samples
                    .get_mut(sample)
                    .ok_or(InvalidGraph("unknown sample"))?
                    .0 = position
            }
            (EditableNode::Blend2D { samples, .. }, Self::Blend2D { sample, position }) => {
                samples
                    .get_mut(sample)
                    .ok_or(InvalidGraph("unknown sample"))?
                    .0 = position
            }
            _ => return Err(InvalidGraph("edit does not match node kind")),
        }
        Ok(())
    }
}

pub struct AnimationGraphPreviewController {
    graph: EditableAnimationGraph,
    undo: Vec<EditableAnimationGraph>,
    redo: Vec<EditableAnimationGraph>,
    preview: Option<Box<dyn LiveGraphPreview>>,
    #[cfg(any(unix, windows))]
    file: Option<(
        std::path::PathBuf,
        Option<crate::asset_baseline::AssetBaseline>,
    )>,
}
impl AnimationGraphPreviewController {
    pub fn from_ron(text: &str) -> Result<Self, Error> {
        Self::load(EditableAnimationGraph::from_ron(text)?)
    }
    pub fn load(graph: EditableAnimationGraph) -> Result<Self, Error> {
        graph.to_source()?;
        Ok(Self {
            graph,
            undo: vec![],
            redo: vec![],
            preview: None,
            #[cfg(any(unix, windows))]
            file: None,
        })
    }

    /// Keep the identity and digest observed at open time for conflict-checked saves.
    #[cfg(any(unix, windows))]
    pub fn open(path: &std::path::Path) -> std::io::Result<Self> {
        use std::io::{Error, ErrorKind};
        let (baseline, bytes) =
            crate::asset_baseline::AssetBaseline::read(path, MAX_ANIMATION_GRAPH_SOURCE_BYTES)?;
        let text =
            std::str::from_utf8(&bytes).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
        let mut controller =
            Self::from_ron(text).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
        controller.file = Some((path.to_owned(), Some(baseline)));
        Ok(controller)
    }

    /// Publish the current graph atomically while retaining edit identities and history.
    #[cfg(any(unix, windows))]
    pub fn save(&mut self) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};
        let text = self
            .export_ron()
            .map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
        let (path, baseline) = self.file.as_mut().ok_or(ErrorKind::NotConnected)?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or(ErrorKind::InvalidInput)?;
        crate::asset_baseline::AssetBaseline::publish(baseline, path, name, text.as_bytes())
    }
    pub fn graph(&self) -> &EditableAnimationGraph {
        &self.graph
    }
    pub fn export_ron(&self) -> Result<String, Error> {
        self.graph.to_ron()
    }
    pub fn attach(
        &mut self,
        build: impl FnOnce(&EditableAnimationGraph) -> Result<Box<dyn LiveGraphPreview>, Error>,
    ) -> Result<(), Error> {
        self.preview = Some(build(&self.graph)?);
        Ok(())
    }
    pub fn snapshot(&self) -> Option<&AnimationGraphPreviewSnapshot> {
        self.preview.as_ref().map(|p| p.snapshot())
    }
    pub fn command(&mut self, cmd: PreviewCommand) -> Result<(), Error> {
        self.preview
            .as_mut()
            .ok_or(InvalidGraph("no preview rig attached"))?
            .command(cmd)
    }
    pub fn toggle_play(&mut self) -> Result<(), Error> {
        self.command(if self.snapshot().is_some_and(|s| s.playing) {
            PreviewCommand::Pause
        } else {
            PreviewCommand::Play
        })
    }
    pub fn edit(&mut self, path: &[GraphBranch], edit: GraphEdit) -> Result<(), Error> {
        let mut candidate = self.graph.clone();
        edit.apply(resolve(&mut candidate.root, path)?)?;
        candidate.to_source()?;
        if let Some(p) = &mut self.preview {
            p.replace_graph(&candidate)?;
        }
        if self.undo.len() == 64 {
            self.undo.remove(0);
        }
        self.undo
            .push(std::mem::replace(&mut self.graph, candidate));
        self.redo.clear();
        Ok(())
    }
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn undo(&mut self) -> Result<(), Error> {
        self.history(false)
    }
    pub fn redo(&mut self) -> Result<(), Error> {
        self.history(true)
    }
    fn history(&mut self, redo: bool) -> Result<(), Error> {
        let (from, to) = if redo {
            (&mut self.redo, &mut self.undo)
        } else {
            (&mut self.undo, &mut self.redo)
        };
        let next = from.last().ok_or(InvalidGraph("empty graph history"))?;
        if let Some(p) = &mut self.preview {
            p.replace_graph(next)?;
        }
        to.push(std::mem::replace(&mut self.graph, from.pop().unwrap()));
        Ok(())
    }
}
