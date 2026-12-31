use super::*;
use crate::stream::{ResidentStreamOpenError, open_resident_stream};
use nara_app::tasks::io_pool;
use nara_asset::{AssetLoadError, AssetProductRef};

impl AudioStreamPlayback {
    pub(super) fn resolve_asset(
        &mut self,
        clip: AssetId,
        assets: Option<(&RuntimeAssetSource, u64)>,
        mixer: &mut AudioMixer,
        bus: &AudioBusId,
    ) -> Option<AudioStream> {
        let Some((source, generation)) = assets else {
            self.asset = None;
            self.source = None;
            if self.request == Some(Request::Stop) {
                self.reset(PlaybackState::Stopped);
            } else {
                self.begin_candidate(PlaybackState::WaitingForClip);
            }
            return None;
        };
        let key = (clip, generation);
        if self.request == Some(Request::Stop) {
            self.request = None;
            self.asset = Some(StreamAsset {
                key,
                state: StreamAssetState::Stopped,
            });
            self.source = None;
            self.reset(PlaybackState::Stopped);
            return None;
        }
        if self.asset.as_ref().is_none_or(|asset| {
            let stale = matches!(&asset.state, StreamAssetState::Loading(r)
                if !r.output.matches(&mixer.output_identity(), r.epoch));
            asset.key != key
                || stale
                || matches!(
                    asset.state,
                    StreamAssetState::Failed
                        | StreamAssetState::Stopped
                        | StreamAssetState::Released
                ) && self.request == Some(Request::Play)
        }) {
            let request = match StreamRequest::new(source.clone(), clip, mixer, bus) {
                Ok(request) => request,
                Err(error) => {
                    mixer.rejected(bus, rejection(&error));
                    self.request = None;
                    self.asset = Some(StreamAsset {
                        key,
                        state: StreamAssetState::Failed,
                    });
                    self.candidate_failed(error);
                    return None;
                }
            };
            self.asset = Some(StreamAsset {
                key,
                state: StreamAssetState::Loading(request),
            });
            self.source = None;
            self.terminal_source = None;
            self.begin_candidate(PlaybackState::WaitingForClip);
        }
        let asset = self.asset.as_mut()?;
        if let StreamAssetState::Loading(request) = &mut asset.state
            && request.task.as_ref().is_some_and(|t| t.is_finished())
            && let Some(task) = request.task.take()
        {
            match task.finish() {
                Ok(stream) => asset.state = StreamAssetState::Ready(stream),
                Err(error) => {
                    mixer.rejected(bus, rejection(&error));
                    asset.state = StreamAssetState::Failed;
                    self.request = None;
                    self.candidate_failed(error);
                    return None;
                }
            }
        }
        match &asset.state {
            StreamAssetState::Ready(stream) => Some(stream.clone()),
            _ => None,
        }
    }
}

impl StreamRequest {
    pub(super) fn new(
        source: RuntimeAssetSource,
        clip: AssetId,
        mixer: &AudioMixer,
        bus: &AudioBusId,
    ) -> Result<Self, AudioError> {
        let output = mixer.output_identity();
        let epoch = mixer.audio_epoch();
        let lease = mixer.pump.task_lease()?;
        let probe = mixer.reserve_stream_decoder(bus)?;
        #[cfg(feature = "cooked")]
        let cancel = nara_asset::SegmentCancellation::default();
        #[cfg(feature = "cooked")]
        let request_cancel = cancel.clone();
        let task = io_pool().spawn(async move {
            let _lease = lease;
            let _probe = probe;
            let reference = AssetProductRef::primary(clip);
            let first = open_resident_stream(&source, reference);
            #[cfg(feature = "cooked")]
            let opened = match first {
                Err(ResidentStreamOpenError::NotResident) => {
                    source
                        .request_product(reference, &request_cancel)
                        .await
                        .map_err(|error| AudioError::ClipLoadFailed(error.to_string()))?;
                    open_resident_stream(&source, reference)
                }
                other => other,
            };
            #[cfg(not(feature = "cooked"))]
            let opened = first;
            opened.map_err(|error| match error {
                ResidentStreamOpenError::NotResident => AudioError::ClipLoadFailed(
                    AssetLoadError::NotResident { reference }.to_string(),
                ),
                ResidentStreamOpenError::Load(error) => {
                    AudioError::ClipLoadFailed(error.to_string())
                }
                ResidentStreamOpenError::Stream(error) => AudioError::from(error),
            })
        });
        Ok(Self {
            output,
            epoch,
            task: Some(mixer.pump.register_open(task)),
            #[cfg(feature = "cooked")]
            cancel,
        })
    }
}

#[cfg(feature = "cooked")]
impl Drop for StreamRequest {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
