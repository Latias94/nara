use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use nara_core::{AssetId, Diagnostic, DiagnosticSeverity};
use nara_editor_core::{
    EditorRegistry,
    play::{PlayControl, PlayError, PlayModeSession, PlayState, PostPlayReview, flatten_snapshot},
};
use nara_project::{
    EditorPlayMode,
    play::{BuildError, BuildEvent, BuildRequest, OutputLine, OutputStream},
    workflow::{
        CargoPackage, ProjectTrust, SCHEMA_BINARY, SchemaCacheError, read_project_manifest,
        refresh_schema_interruptible,
    },
};
use nara_reflect::ComponentSchemaCatalog;
use nara_scene::authoring::{SceneDocument, builtin_component_schemas};

pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

pub enum Message {
    Started(SharedPlay),
    Log(Diagnostic),
    Schema(ComponentSchemaCatalog),
    Play {
        mode: EditorPlayMode,
        state: PlayState,
        pending: Option<PlayControl>,
        steps: u64,
    },
    PlayControlResult {
        control: PlayControl,
        result: Result<(), String>,
    },
    Review(Box<PostPlayReview>),
    Finished(Result<(), String>),
}

pub type SharedPlay = Arc<Mutex<PlayModeSession>>;

pub struct Job {
    pub messages: Receiver<Message>,
    controls: Sender<PlayControl>,
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Job {
    pub fn refresh(
        project: PathBuf,
        trust: ProjectTrust,
        wake: Option<WakeCallback>,
    ) -> io::Result<Self> {
        Self::spawn(wake, move |cancel, _, messages| {
            if let Some(schema) = discover_schema(&project, trust, cancel, messages)? {
                messages.send(Message::Schema(schema));
            }
            Ok(())
        })
    }

    pub fn play(
        project: PathBuf,
        document: SceneDocument,
        prefabs: BTreeMap<AssetId, SceneDocument>,
        mut schemas: ComponentSchemaCatalog,
        trust: ProjectTrust,
        wake: Option<WakeCallback>,
    ) -> io::Result<Self> {
        Self::spawn(wake, move |cancel, controls, messages| {
            let document = if read_project_manifest(&project)?.editor.play
                == EditorPlayMode::Snapshot
            {
                match flatten_snapshot(&document, &prefabs, &schemas)? {
                    Some(snapshot) => snapshot,
                    None => {
                        let Some(project_schemas) =
                            discover_schema(&project, trust, cancel, messages)?
                        else {
                            return Ok(());
                        };
                        let registry = EditorRegistry::new(
                            builtin_component_schemas()?,
                            project_schemas.clone(),
                        )?;
                        schemas = registry.catalog().clone();
                        let snapshot = flatten_snapshot(&document, &prefabs, &schemas)?
                            .ok_or_else(|| anyhow::anyhow!("The captured prefab instances contain components the project Schema cannot decode"))?;
                        messages.send(Message::Schema(project_schemas));
                        snapshot
                    }
                }
            } else {
                document
            };
            let play = match PlayModeSession::start(
                &project,
                &document,
                schemas.components(),
                trust,
                || cancel.load(Ordering::Relaxed),
                |event| build_message(messages, event),
            ) {
                Err(PlayError::Cancelled) => return Ok(()),
                result => result?,
            };
            let mode = play.mode();
            let shared = Arc::new(Mutex::new(play));
            messages.send(Message::Started(shared.clone()));
            let mut previous = None;
            let result = loop {
                if cancel.load(Ordering::Relaxed) {
                    break Ok(());
                }
                let mut play = shared.lock().unwrap_or_else(|e| e.into_inner());
                let delivered =
                    deliver_controls(&controls, messages, |control| play.control(control));
                let state = match play.poll(|line| process_line(messages, line)) {
                    Ok(state) => state,
                    Err(error) => break Err(error.into()),
                };
                let now = (state, play.pending_control(), play.completed_steps());
                if delivered || previous != Some(now) {
                    messages.send(Message::Play {
                        mode,
                        state,
                        pending: now.1,
                        steps: now.2,
                    });
                    previous = Some(now);
                }
                if let PlayState::Exited(status) = state {
                    break if status.success() {
                        Ok(())
                    } else {
                        Err(anyhow::anyhow!("Game exited with {status}"))
                    };
                }
                drop(play);
                thread::sleep(Duration::from_millis(16));
            };
            let mut play = shared.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(play.state(), PlayState::Exited(_)) {
                play.stop(|line| process_line(messages, line))?;
            }
            if let Some(review) = play.take_post_play_review() {
                messages.send(Message::Review(Box::new(review)));
            }
            result
        })
    }

    fn spawn(
        wake: Option<WakeCallback>,
        work: impl FnOnce(&AtomicBool, Receiver<PlayControl>, &MessageSink) -> anyhow::Result<()>
        + Send
        + 'static,
    ) -> io::Result<Self> {
        let (messages, output) = mpsc::channel();
        let (controls, input) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let sink = MessageSink { tx: messages, wake };
        let worker = thread::Builder::new()
            .name("nara-editor-project".into())
            .spawn(move || {
                let result = work(&token, input, &sink).map_err(|error| format!("{error:#}"));
                sink.send(Message::Finished(result));
            })?;
        Ok(Self {
            messages: output,
            controls,
            cancel,
            thread: Some(worker),
        })
    }

    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn control(&self, control: PlayControl) -> io::Result<()> {
        self.controls
            .send(control)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the Play worker has stopped"))
    }
}

struct MessageSink {
    tx: Sender<Message>,
    wake: Option<WakeCallback>,
}

impl MessageSink {
    fn send(&self, message: Message) {
        let _ = self.tx.send(message);
        if let Some(wake) = &self.wake {
            wake();
        }
    }
}

fn discover_schema(
    project: &std::path::Path,
    trust: ProjectTrust,
    cancel: &AtomicBool,
    messages: &MessageSink,
) -> anyhow::Result<Option<ComponentSchemaCatalog>> {
    let package = CargoPackage::read(project)?;
    let features = package
        .required_features(SCHEMA_BINARY)
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let request = BuildRequest {
        features: &features,
        ..BuildRequest::new(project, package.name(), SCHEMA_BINARY)
    };
    match refresh_schema_interruptible(
        &request,
        trust,
        || cancel.load(Ordering::Relaxed),
        |event| build_message(messages, event),
    ) {
        Err(SchemaCacheError::Interrupted | SchemaCacheError::Build(BuildError::Interrupted)) => {
            Ok(None)
        }
        result => Ok(Some(result?)),
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}

fn deliver_controls(
    controls: &Receiver<PlayControl>,
    messages: &MessageSink,
    mut deliver: impl FnMut(PlayControl) -> Result<(), PlayError>,
) -> bool {
    let mut delivered = false;
    for control in controls.try_iter() {
        let result = deliver(control).map_err(|error| error.to_string());
        delivered |= result.is_ok();
        messages.send(Message::PlayControlResult { control, result });
    }
    delivered
}

fn build_message(messages: &MessageSink, event: BuildEvent) {
    match event {
        BuildEvent::Output(line) => process_line(messages, line),
        BuildEvent::Diagnostic { diagnostic, .. } => {
            messages.send(Message::Log(diagnostic.diagnostic()));
        }
    }
}

fn process_line(messages: &MessageSink, line: OutputLine) {
    let severity = match line.stream {
        OutputStream::Stdout => DiagnosticSeverity::Info,
        OutputStream::Stderr => DiagnosticSeverity::Warning,
    };
    messages.send(Message::Log(Diagnostic {
        severity,
        message: line.text,
        code: None,
        location: None,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_delivery_reports_rejections_even_without_play_progress() {
        let (input, controls) = mpsc::channel();
        let (tx, output) = mpsc::channel();
        let sink = MessageSink { tx, wake: None };
        input.send(PlayControl::Step).unwrap();
        let delivered = deliver_controls(&controls, &sink, |control| {
            Err(PlayError::ControlUnavailable(control, PlayState::Running))
        });
        assert!(!delivered);
        assert!(matches!(
            output.try_recv().unwrap(),
            Message::PlayControlResult {
                control: PlayControl::Step,
                result: Err(_),
            }
        ));

        input.send(PlayControl::Pause).unwrap();
        assert!(deliver_controls(&controls, &sink, |_| Ok(())));
        assert!(matches!(
            output.try_recv().unwrap(),
            Message::PlayControlResult {
                control: PlayControl::Pause,
                result: Ok(()),
            }
        ));
    }
}
