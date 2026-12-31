//! A 20 fps, all-intra tactical display. The game clock also freezes the sweep on pause.
use super::*;
use nara::{
    render_wgpu::{RenderMemoryBudget, RenderPassRegistry},
    video::*,
    video_render::{VideoTexture, video_limits_for_budget},
};
use std::{f32::consts::TAU, sync::Arc, time::Duration};

const SIZE: [u32; 2] = [256, 144];
const FRAMES: usize = 32;
const FRAME_US: i64 = 50_000;
const PERIOD: i64 = FRAME_US * FRAMES as i64;

// Limited-range BT.709 Y, Cb, Cr. Draw at chroma resolution so the fine reticle
// and orange contacts remain aligned after 4:2:0 subsampling.
fn scope(x: i32, y: i32, phase: f32) -> [u8; 3] {
    const INK: [u8; 3] = [29, 142, 121];
    const GRID: [u8; 3] = [81, 151, 102];
    const CYAN: [u8; 3] = [190, 154, 39];
    const ALERT: [u8; 3] = [164, 59, 181];
    let p = Vec2::new((x - 40) as f32, (y - 36) as f32);
    let r = p.length();
    let angle = phase * TAU;
    if r <= 33. {
        for (bearing, range) in [(0.4, 13.), (2.7, 25.), (5.1, 21.)] {
            let contact = Vec2::from_angle(bearing + 0.19 * angle.sin()) * range;
            if (p - contact).abs().element_sum() < 2.5 {
                return ALERT;
            }
        }
        let age = (angle - p.y.atan2(p.x)).rem_euclid(TAU);
        if age < 0.07 || r > 32. {
            return CYAN;
        }
        if x == 40 || y == 36 || (r % 10.) < 0.8 {
            return GRID;
        }
        return [32 + (113. * (1. - age).max(0.)) as u8, 151, 102];
    }
    if (82..122).contains(&x) {
        let col = x - 82;
        if (6..10).contains(&y) && col % 8 < 6 {
            return ALERT;
        }
        if (16..49).contains(&y) && (y - 16) % 6 < 3 {
            let level = 23. + 14. * (angle + (y / 6) as f32).sin();
            return if (col as f32) < level { CYAN } else { GRID };
        }
        if (y - 59 - (5. * (angle + col as f32 * 0.34).cos()) as i32).abs() < 2 {
            return ALERT;
        }
    }
    if x % 8 == 0 || y % 8 == 0 {
        [44, 142, 121]
    } else {
        INK
    }
}

fn encode(index: usize) -> Result<Arc<[u8]>, VideoError> {
    let [width, height] = SIZE.map(|n| n as usize);
    let mut luma = vec![0; width * height];
    let mut cb = Vec::with_capacity(luma.len() / 4);
    let mut cr = Vec::with_capacity(luma.len() / 4);
    for y in 0..height / 2 {
        for x in 0..width / 2 {
            let [l, u, v] = scope(x as i32, y as i32, index as f32 / FRAMES as f32);
            let start = 2 * (y * width + x);
            for offset in [start, start + width] {
                luma[offset..offset + 2].fill(l);
            }
            cb.push(u);
            cr.push(v);
        }
    }
    let plane = |bytes: Vec<u8>, stride| Plane {
        rows: bytes.len() / stride,
        bytes: bytes.into(),
        offset: 0,
        stride,
        row_bytes: stride,
    };
    let frame = DecodedVideoFrame {
        stream_generation: StreamGeneration::default(),
        pts: MediaTime(index as i64 * FRAME_US),
        duration: Duration::from_micros(FRAME_US as u64),
        coded_size: SIZE,
        display_size: SIZE,
        visible_rect: VisibleRect::full(SIZE),
        rotation: Rotation::R0,
        pixel_format: PixelFormat::I420,
        color: ColorInfo::default(),
        storage: FrameStorage::Cpu(CpuPlanes(vec![
            plane(luma, width),
            plane(cb, width / 2),
            plane(cr, width / 2),
        ])),
    };
    Ok(IntraVideoDecoder::encode(&frame)?.into())
}

pub struct Briefing {
    packets: Vec<Arc<[u8]>>,
    next: usize,
    player: VideoPlayer<IntraVideoDecoder>,
    clock: MediaClock,
    pub texture: VideoTexture,
    pending: Option<u64>,
}

pub fn install(world: &mut World) -> DemoResult<TextureRef> {
    let config = VideoStreamConfig {
        codec: VideoCodec::Intra,
        coded_size: SIZE,
        format: PixelFormat::I420,
        color: ColorInfo::default(),
        profile: 0,
        bit_depth: 8,
        codec_private: vec![],
    };
    let budget = RenderMemoryBudget::effective(world);
    let mut player = VideoPlayer::new(
        IntraVideoDecoder::default(),
        video_limits_for_budget(&budget),
    );
    let generation = player.open(config.clone())?;
    player.play()?;
    let texture = VideoTexture::for_budget(config, SIZE, generation, &budget, false)?;
    let material_input = texture.texture_ref();
    let packets = (0..FRAMES).map(encode).collect::<Result<_, _>>()?;
    let packet = RenderImagePacket::new(texture.image(), Extent2d::new(SIZE[0], SIZE[1]).unwrap())?;
    world
        .non_send_mut::<RenderPassRegistry>()
        .register_image_producer(texture.image(), texture.clone())?;
    world.resource_mut::<RenderImageTargets>().insert(packet);
    world.insert_non_send(Briefing {
        packets,
        next: 0,
        player,
        clock: MediaClock::new(MediaClockMode::GameScaled, generation, 0, MediaTime(0)),
        texture,
        pending: None,
    });
    Ok(material_input)
}

pub fn play(time: Res<VirtualTime>, mut feed: NonSendMut<Briefing>) -> SystemResult {
    let feed = &mut *feed;
    feed.clock
        .advance(Duration::ZERO, time.delta(), None)
        .ok_or(VideoError::InvalidState)?;
    // A simulation-only update or a busy upload ring can leave a submission pending.
    let commits = feed.texture.stats().commits;
    if feed.pending == Some(commits) {
        return Ok(());
    }
    if let Some(frame) = feed.next_frame(time.elapsed())? {
        feed.texture.submit(frame)?;
        feed.pending = Some(commits);
    }
    Ok(())
}

impl Briefing {
    fn rebind_at(&mut self, position: MediaTime, seek: bool) -> Result<(), VideoError> {
        let generation = if seek {
            self.player.seek(position)?
        } else {
            self.player.generation()
        };
        self.player.play()?;
        self.texture.reset(generation)?;
        self.clock = MediaClock::new(MediaClockMode::GameScaled, generation, 0, position);
        self.next = (position.0 / FRAME_US) as usize;
        Ok(())
    }

    fn next_frame(&mut self, now: Duration) -> Result<Option<DecodedVideoFrame>, VideoError> {
        if self.clock.position.0 >= PERIOD {
            let position = MediaTime(self.clock.position.0 % PERIOD);
            self.rebind_at(position, true)?;
        } else if self.player.generation() != self.clock.generation() {
            self.rebind_at(self.clock.position, false)?;
        }
        while self.next < FRAMES && self.player.packet_room().0 > 0 {
            let packet = EncodedVideoPacket {
                generation: self.player.generation(),
                track: 1,
                pts: MediaTime(self.next as i64 * FRAME_US),
                dts: None,
                duration: Duration::from_micros(FRAME_US as u64),
                keyframe: true,
                data: self.packets[self.next].clone(),
            };
            if let EnqueueResult::Backpressure(_) = self.player.enqueue(packet)? {
                break;
            }
            self.next += 1;
            if self.next == FRAMES {
                self.player.end_of_stream(self.player.generation())?;
            }
        }
        self.player.pump()?;
        let frame = self.player.present(&mut self.clock, now)?;
        if self.player.generation() != self.clock.generation() {
            self.rebind_at(self.clock.position, false)?;
        }
        Ok(frame)
    }
}

#[cfg(test)]
#[test]
fn radar_restarts_at_the_first_intra_frame() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let world = app.world_mut()?;
    install(world)?;
    let mut radar = world.non_send_mut::<Briefing>();
    let dt = Duration::from_micros(FRAME_US as u64);
    for index in 0..=2 * FRAMES {
        let frame = radar
            .next_frame(dt * index as u32)?
            .ok_or("missing radar frame")?;
        assert_eq!(frame.pts, MediaTime((index % FRAMES) as i64 * FRAME_US));
        assert_eq!(frame.stream_generation, radar.player.generation());
        assert_eq!(frame.pixel_format, PixelFormat::I420);
        assert_eq!(frame.color.matrix, MatrixCoefficients::Bt709);
        radar.clock.advance(Duration::ZERO, dt, None).unwrap();
    }
    Ok(())
}
