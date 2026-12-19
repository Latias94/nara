//! Two sample-aligned eight-beat stems with a short fade on mute.
use super::*;
use std::f32::consts::TAU;

const RATE: u32 = 24000;
const FRAMES: u32 = RATE * 8;

fn phrase(bells: bool) -> Result<AudioClip, AudioClipError> {
    let bytes = FRAMES * 2;
    let mut wav = Vec::with_capacity((bytes + 44) as usize);
    wav.extend(b"RIFF");
    wav.extend((36 + bytes).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(RATE.to_le_bytes());
    wav.extend((RATE * 2).to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(bytes.to_le_bytes());
    for frame in 0..FRAMES {
        let t = frame as f32 / RATE as f32;
        let sample = if bells {
            let hz = [440., 659., 587., 494., 330., 440., 392., 294.][t as usize];
            let u = t.fract();
            let phase = TAU * u * hz;
            let envelope = (1. - (-120. * u).exp()) * (-5. * u).exp() * (1. - u);
            0.16 * envelope * (phase.sin() + 0.27 * (phase * 2.01).sin())
        } else {
            let phase = t * TAU;
            0.04 * ((phase * 110.).sin() + (phase * 165.).sin() + (phase * 246.875).sin())
                * (0.8 - 0.2 * (phase / 8.).cos())
        };
        wav.extend(((sample * i16::MAX as f32) as i16).to_le_bytes());
    }
    AudioClip::from_bytes(wav)
}

pub fn install(app: &mut App) -> DemoResult {
    let mut stems = Vec::new();
    for name in ["drone", "bells"] {
        let clip = add_asset(app.world_mut()?, phrase(name == "bells")?)?;
        stems.push(MusicStemSpec {
            name: name.into(),
            clip,
            initial_weight: 0.,
        });
    }
    let mixes = vec![
        MusicStateMix::new("mute", [0., 0.]),
        MusicStateMix::new("festival", [0.72, 0.85]),
    ];
    app.insert_resource(MusicDeck::new(MusicClock::new(60., 4)?, stems, mixes)?)?;
    install_controls(app)
}

pub(super) fn install_controls(app: &mut App) -> DemoResult {
    app.add_systems(
        Update,
        |keys: Res<ButtonInput<KeyCode>>,
         mut playing: Local<bool>,
         mut deck: ResMut<MusicDeck>|
         -> SystemResult {
            if keys.just_pressed(KeyCode::KeyM) {
                *playing = !*playing;
                deck.transition_to_state(
                    if *playing { "festival" } else { "mute" },
                    BeatQuantize::Immediate,
                    0.25,
                )?;
            }
            Ok(())
        },
    )?;
    Ok(())
}
