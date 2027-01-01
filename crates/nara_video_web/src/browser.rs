use nara_video::*;
use nara_video_render::{ExternalFrameCopy, WgpuRenderError};
use std::time::Duration;
use wasm_bindgen::{JsCast, prelude::*};
use web_sys::VideoFrame;
// Each generation owns a distinct callback queue. The callbacks never call back
// into Rust, even if a browser delivers output after close or a rejected flush.
#[wasm_bindgen(inline_js = r#"
const progressTimeoutMs=5000;
const validDimension=n=>Number.isInteger(n) && n>0 && n<=16384;
// WebM preroll can start before zero. Reserve the first unsafe integer for hidden pictures.
const validTiming=(pts,duration)=>Number.isSafeInteger(pts) && Number.isSafeInteger(duration) && duration>=0;
// Hardware decoders can expose padded backing surfaces. WebGPU copies the
// visible picture, while the portable player accounts for the stream dimensions.
function matchesPicture(f,w,h) {
  if(!validDimension(f.codedWidth) || !validDimension(f.codedHeight))return false;
  if(f.codedWidth===w && f.codedHeight===h)return true;
  const v=f.visibleRect;
  return v?.width===w && v.height===h && Number.isInteger(v.x) && Number.isInteger(v.y) &&
         v.x>=0 && v.y>=0 && v.x+w<=f.codedWidth && v.y+h<=f.codedHeight;
}
export async function probe(codec,w,h) {
  if (!validDimension(w) || !validDimension(h)) return false;
  if (!globalThis.VideoDecoder || !globalThis.EncodedVideoChunk) return false;
  const r=await VideoDecoder.isConfigSupported({codec,codedWidth:w,codedHeight:h});
  return r.supported === true;
}
export function revoke(s) {
  if (!s.active) return;
  s.active=false;
  s.decoder.ondequeue=null;
  s.boundary=null;
  s.draining=false;
  s.reorder=0;
  s.inFlight.length=0;
  for(const f of s.issued) f.close();
  s.issued.clear();
  for(const f of s.frames.splice(0)) f.close();
  if(s.decoder.state!=='closed') s.decoder.close();
}
export function create(codec,w,h) {
  if(!validDimension(w) || !validDimension(h))throw RangeError("invalid coded dimensions");
  const s={active:true,reorder:0,lastProgress:performance.now(),issued:new Set(),inFlight:[],frames:[],credit:3,outputLimit:3,failed:false,draining:false,done:false};
  const fail=()=>{if(s.active){s.failed=true; revoke(s)}};
  s.decoder=new VideoDecoder({output(f){
    // A hidden Matroska block can still produce a decoded picture. Its private
    // timestamp is outside the accepted media domain, so it needs no side table.
    if(f.timestamp===-9007199254740992){f.close();return;}
    if(!s.active) { f.close();return; }
    // Validate before WebIDL getters can narrow malformed numbers to u32.
    if(!validTiming(f.timestamp,f.duration ?? 0) || !matchesPicture(f,w,h) ||
       !validDimension(f.displayWidth) || !validDimension(f.displayHeight)){
      f.close();fail();return;
    }
    if(!s.reorder || s.frames.length+s.issued.size>=s.outputLimit){
      s.overflow=true;
      f.close();fail();return;
    }
    // Transfer one display reservation to a delivered frame. Dequeue only frees input.
    s.reorder--;
    s.lastProgress=performance.now();
    s.frames.push(f);
  },error:fail});
  s.decoder.ondequeue=()=>{
    if(!s.active)return;
    // WebCodecs has consumed the compressed bytes even for invisible packets.
    s.lastProgress=performance.now();
    s.inFlight.splice(0,Math.max(0,s.inFlight.length-s.decoder.decodeQueueSize));
  };
  s.flush=onComplete=>{
    try{return s.decoder.flush().then(()=>{if(s.active)onComplete()},fail)}
    catch(error){fail();throw error}
  };
  try{s.decoder.configure({codec,codedWidth:w,codedHeight:h})}catch(e){revoke(s);throw e}
  return s;
}
// Credits limit decoded frames only. Shrinking a live window cannot revoke leases.
export function credit(s,n){
  if(!s.active)return;
  s.credit=n;
  if(!s.started && n>0)s.outputLimit=n;
}
export function waiting(s){
  // A queued picture only needs a renewed delivery grant, never another callback.
  if(s.frames.length && s.credit<=0)return 0;
  // Reorder reservations can still be settled by output or keyframe flush.
  if(!s.boundary && !s.draining && !s.reorder && !s.inFlight.length &&
     s.issued.size && s.issued.size>=s.outputLimit)return 1;
  if(!s.draining && !s.reorder && !s.inFlight.length)return 0;
  return performance.now()-s.lastProgress<progressTimeoutMs ? 2 : 0;
}
export function overflowed(s){return s.overflow===true}
export function queued(s){return s.inFlight.length}
export function pending(s){return s.inFlight.reduce((a,p)=>a+p.bytes,0)}
export function revoked(s,f){return !s.active || !s.issued.has(f) || !f.codedWidth || !f.codedHeight}
export function release(s,f){if(s.issued.delete(f)){s.lastProgress=performance.now();f.close()}}
export function send(s,key,pts,duration,bytes,invisible=false){
  if(s.failed || !s.active || s.draining)throw Error('decoder unavailable');
  if(!validTiming(pts,duration))throw RangeError("invalid packet timing");
  if(s.boundary || queued(s)>=3 || s.decoder.decodeQueueSize>=8 || pending(s)+bytes.length>8388608)return false;
  if(!invisible && s.credit<=0)return false;
  // Once a stalled dependency chain is broken, only a key can restart it.
  // Consume the intervening deltas within the player's normal pump budget.
  if(s.awaitKey && !key)return true;
  const full=s.frames.length+s.reorder>=s.credit || s.frames.length+s.issued.size+s.reorder>=s.outputLimit;
  if((s.awaitKey && s.reorder) || (!invisible && full)){
    // If output count was unknown, flush only before an independently decodable key.
    // Retrying a dependent chunk after flush would violate the WebCodecs contract.
    if(s.reorder && !s.inFlight.length && !s.frames.length){
      if(!key){
        if(performance.now()-s.lastProgress<progressTimeoutMs)return false;
        s.awaitKey=true;
        return true;
      }
      s.lastProgress=performance.now();s.boundary=s.flush(()=>{
        s.reorder=0;s.boundary=null;s.lastProgress=performance.now();
      });
    }
    return false;
  }
  const init={type:key?'key':'delta',timestamp:invisible?-9007199254740992:pts,data:bytes};
  if(duration>0)init.duration=duration;
  s.awaitKey=false;
  s.started=true;
  if(!invisible)s.reorder++;
  s.lastProgress=performance.now();
  s.inFlight.push({bytes:bytes.length});
  try{s.decoder.decode(new EncodedVideoChunk(init))}catch(e){s.failed=true;revoke(s);throw e}
  return true;
}
export function receive(s){
  if(!s.active)throw Error('decoder unavailable');
  if(s.credit<=0)return undefined;
  const f=s.frames.shift();
  if(f){s.credit--;s.issued.add(f)}
  return f;
}
export function drain(s){
  if(!s.active)throw Error('decoder unavailable');
  if(!s.draining){
    s.draining=true;
    s.lastProgress=performance.now();
    s.flush(()=>{s.inFlight.length=0;s.reorder=0;s.done=true});
  }
  return s.done && s.frames.length===0;
}
"#)]
extern "C" {
    #[wasm_bindgen(catch)]
    async fn probe(codec: &str, w: u32, h: u32) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn create(codec: &str, w: u32, h: u32) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn revoke(state: &JsValue) -> Result<(), JsValue>;
    fn waiting(state: &JsValue) -> u32;
    fn overflowed(state: &JsValue) -> bool;
    fn queued(state: &JsValue) -> u32;
    fn pending(state: &JsValue) -> u32;
    fn revoked(state: &JsValue, frame: &VideoFrame) -> bool;
    fn release(state: &JsValue, frame: &VideoFrame);
    fn credit(state: &JsValue, n: u32);
    #[wasm_bindgen(catch)]
    fn send(
        state: &JsValue,
        key: bool,
        pts: f64,
        duration: f64,
        bytes: &[u8],
        invisible: bool,
    ) -> Result<bool, JsValue>;
    #[wasm_bindgen(catch)]
    fn receive(state: &JsValue) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn drain(state: &JsValue) -> Result<bool, JsValue>;
}
pub struct WebVideoFrameLease(VideoFrame, JsValue, StreamGeneration);
impl WebVideoFrameLease {
    /// Pass ownership to the producer without allowing the caller to retag a stale frame.
    pub fn submit(self, destination: &crate::VideoTexture) -> Result<(), VideoError> {
        destination.submit_external(self.2, self)
    }
}
impl Drop for WebVideoFrameLease {
    fn drop(&mut self) {
        release(&self.1, &self.0)
    }
}
impl ExternalFrameCopy for WebVideoFrameLease {
    fn is_revoked(&self) -> bool {
        revoked(&self.1, &self.0)
    }
    fn copy(&self, queue: &wgpu::Queue, target: &wgpu::Texture) -> Result<(), WgpuRenderError> {
        let frame = &self.0;
        let size = target.size();
        if self.is_revoked()
            || size.width != frame.display_width()
            || size.height != frame.display_height()
            || size.depth_or_array_layers != 1
            || target.sample_count() != 1
            || target.dimension() != wgpu::TextureDimension::D2
            || target.format() != wgpu::TextureFormat::Rgba8UnormSrgb
            || !target
                .usage()
                .contains(wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::RENDER_ATTACHMENT)
        {
            return Err(WgpuRenderError::InvalidTarget("external video copy"));
        }
        queue.copy_external_image_to_texture(
            &wgpu::CopyExternalImageSourceInfo {
                source: wgpu::ExternalImageSource::VideoFrame(Clone::clone(frame)),
                origin: wgpu::Origin2d::ZERO,
                flip_y: false,
            },
            wgpu::CopyExternalImageDestInfo {
                texture: target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
                color_space: wgpu::PredefinedColorSpace::Srgb,
                premultiplied_alpha: true,
            },
            size,
        );
        Ok(())
    }
}
/// The host supplies a complete RFC 6381 codec string including level and bit depth.
pub struct WebVideoDecoder {
    codec: String,
    size: [u32; 2],
    state: Option<JsValue>,
    generation: StreamGeneration,
}
impl WebVideoDecoder {
    pub async fn supported(codec: String, size: [u32; 2]) -> Result<Self, VideoError> {
        if !matches!(codec.split('.').next(), Some("vp09" | "av01"))
            || probe(&codec, size[0], size[1])
                .await
                .ok()
                .and_then(|v| v.as_bool())
                != Some(true)
        {
            return Err(VideoError::UnsupportedCodec);
        }
        Ok(Self {
            codec,
            size,
            state: None,
            generation: StreamGeneration::default(),
        })
    }
    fn state(&self) -> Result<&JsValue, VideoError> {
        let state = self.state.as_ref().ok_or(VideoError::InvalidState)?;
        if overflowed(state) {
            return Err(VideoError::Budget);
        }
        Ok(state)
    }
    fn close(&mut self) {
        if let Some(state) = self.state.take() {
            let _ = revoke(&state);
        }
    }
}
impl Drop for WebVideoDecoder {
    fn drop(&mut self) {
        self.close()
    }
}
impl VideoDecoder for WebVideoDecoder {
    type Lease = WebVideoFrameLease;
    fn capabilities(&self) -> DecoderCapabilities {
        DecoderCapabilities {
            codecs: &[VideoCodec::Vp9, VideoCodec::Av1],
            formats: &[PixelFormat::Rgba8],
            external: true,
            max_size: 16384,
            max_frames: 3,
        }
    }
    fn configure(&mut self, c: &VideoStreamConfig) -> Result<(), VideoError> {
        self.close();
        if self.size != c.coded_size
            || c.format != PixelFormat::Rgba8
            || !matches!(
                (c.codec, self.codec.split('.').next()),
                (VideoCodec::Vp9, Some("vp09")) | (VideoCodec::Av1, Some("av01"))
            )
        {
            return Err(VideoError::UnsupportedCodec);
        }
        self.state =
            Some(create(&self.codec, self.size[0], self.size[1]).map_err(|_| VideoError::Decoder)?);
        Ok(())
    }
    fn minimum_output_window(&self) -> usize {
        2
    }
    fn wait_reason(&self) -> DecoderWait {
        match self.state.as_ref().map(waiting) {
            Some(1) => DecoderWait::ExternalLease,
            Some(2) => DecoderWait::Callback,
            _ => DecoderWait::NoProgress,
        }
    }
    fn minimum_input_window(&self) -> usize {
        2
    }
    fn set_output_credit(&mut self, n: usize) {
        if let Some(state) = &self.state {
            credit(state, n.min(3) as u32)
        }
    }
    fn pending_packets(&self) -> (usize, usize) {
        self.state
            .as_ref()
            .map_or((0, 0), |s| (queued(s) as usize, pending(s) as usize))
    }
    fn enqueue(&mut self, p: EncodedVideoPacket) -> Result<EnqueueResult, VideoError> {
        self.enqueue_picture(p, false)
    }
    fn enqueue_picture(
        &mut self,
        p: EncodedVideoPacket,
        invisible: bool,
    ) -> Result<EnqueueResult, VideoError> {
        if p.generation != self.generation {
            return Err(VideoError::StaleGeneration);
        }
        if p.pts.0.unsigned_abs() >= 1 << 53
            || p.duration.as_micros() >= 1 << 53
            || p.data.len() > 8 << 20
        {
            return Err(VideoError::InvalidPacket);
        }
        if send(
            self.state()?,
            p.keyframe,
            p.pts.0 as f64,
            p.duration.as_micros() as f64,
            &p.data,
            invisible,
        )
        .map_err(|_| VideoError::Decoder)?
        {
            Ok(EnqueueResult::Accepted)
        } else {
            Ok(EnqueueResult::Backpressure(p))
        }
    }
    fn poll_frame(&mut self) -> Result<Option<DecodedVideoFrame<WebVideoFrameLease>>, VideoError> {
        let f = receive(self.state()?).map_err(|_| VideoError::Decoder)?;
        if f.is_undefined() {
            return Ok(None);
        }
        let state = self.state()?;
        let frame = f.dyn_into().map_err(|_| {
            let _ = revoke(state);
            VideoError::Decoder
        })?;
        let lease = WebVideoFrameLease(frame, state.clone(), self.generation);
        let f = &lease.0;
        // The output callback verified the logical picture against this configuration.
        let coded_size = self.size;
        Ok(Some(DecodedVideoFrame {
            stream_generation: self.generation,
            pts: MediaTime(f.timestamp() as i64),
            duration: Duration::from_micros(f.duration().unwrap_or(0.) as u64),
            coded_size,
            display_size: [f.display_width(), f.display_height()],
            visible_rect: VisibleRect::full(coded_size),
            rotation: Rotation::R0,
            pixel_format: PixelFormat::Rgba8,
            color: ColorInfo {
                range: ColorRange::Full,
                transfer: TransferFunction::Srgb,
                ..Default::default()
            },
            storage: FrameStorage::External(lease),
        }))
    }
    fn drain_eos(&mut self) -> Result<bool, VideoError> {
        drain(self.state()?).map_err(|_| VideoError::Decoder)
    }
    fn reset(&mut self, g: StreamGeneration) -> Result<(), VideoError> {
        self.close();
        self.generation = g;
        Ok(())
    }
}
