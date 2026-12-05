//! Synthesised sound presets and chimes — no audio assets ship with Ember.
//!
//! A single long-lived audio worker thread owns the output stream (cpal streams
//! are not `Send`) and plays whatever the rest of the app asks for. That means
//! sounds keep working while the window is minimised or hidden in the tray.

use std::f64::consts::PI;
use std::num::{NonZeroU16, NonZeroU32};
use std::sync::OnceLock;
use std::sync::mpsc::{Sender, channel};

use rodio::buffer::SamplesBuffer;
use rodio::{DeviceSinkBuilder, MixerDeviceSink};
use serde::{Deserialize, Serialize};

use crate::settings::{Chime, SoundPreset};

const SR: u32 = 44_100;

/// The six audible events defined by every sound preset.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SoundEvent {
    AgentStart,
    AgentFinish,
    CommandStart,
    CommandEnd,
    PreEndWarning,
    BatteryLow,
}

impl SoundEvent {
    pub const ALL: [SoundEvent; 6] = [
        SoundEvent::AgentStart,
        SoundEvent::AgentFinish,
        SoundEvent::CommandStart,
        SoundEvent::CommandEnd,
        SoundEvent::PreEndWarning,
        SoundEvent::BatteryLow,
    ];
}

enum AudioCmd {
    PlayChime {
        chime: Chime,
        volume: f32,
    },
    PlayEvent {
        preset: SoundPreset,
        event: SoundEvent,
        volume: f32,
    },
}

static AUDIO_TX: OnceLock<Sender<AudioCmd>> = OnceLock::new();

fn sender() -> &'static Sender<AudioCmd> {
    AUDIO_TX.get_or_init(|| {
        let (tx, rx) = channel::<AudioCmd>();
        let _ = std::thread::Builder::new()
            .name("ember-audio".into())
            .spawn(move || audio_loop(rx));
        tx
    })
}

/// Kick the worker awake so the first real sound is not late.
pub fn warm_up() {
    let _ = sender();
}

/// Queue a legacy chime. Never blocks and never fails loudly.
pub fn play(chime: Chime, volume: f32) {
    let _ = sender().send(AudioCmd::PlayChime {
        chime,
        volume: volume.clamp(0.0, 1.0),
    });
}

/// Queue a preset event sound. `SoundPreset::Silent` and zero volume are no-ops.
pub fn play_event(preset: SoundPreset, event: SoundEvent, volume: f32) {
    let vol = volume.clamp(0.0, 1.0);
    if preset == SoundPreset::Silent || vol <= 0.001 {
        return;
    }
    let _ = sender().send(AudioCmd::PlayEvent {
        preset,
        event,
        volume: vol,
    });
}

fn audio_loop(rx: std::sync::mpsc::Receiver<AudioCmd>) {
    let sink: Option<MixerDeviceSink> = match DeviceSinkBuilder::open_default_sink() {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("ember: audio output unavailable ({e}); sounds disabled");
            None
        }
    };

    while let Ok(cmd) = rx.recv() {
        let Some(sink) = sink.as_ref() else { continue };
        let (data, volume) = match cmd {
            AudioCmd::PlayChime { chime, volume } => (synth(chime), volume),
            AudioCmd::PlayEvent {
                preset,
                event,
                volume,
            } => (synth_event(preset, event), volume),
        };
        if data.is_empty() {
            continue;
        }
        let buffer = SamplesBuffer::new(
            NonZeroU16::new(1).unwrap(),
            NonZeroU32::new(SR).unwrap(),
            data,
        );
        let player = rodio::Player::connect_new(sink.mixer());
        player.set_volume(volume);
        player.append(buffer);
        // Let it ring out even if this handle is dropped.
        player.detach();
    }
}

// ---------------------------------------------------------------------------
// Synthesis primitives
// ---------------------------------------------------------------------------

fn render(ms: u64, f: impl Fn(f64) -> f64) -> Vec<f32> {
    let n = (SR as u64 * ms / 1000) as usize;
    (0..n).map(|i| f(i as f64 / SR as f64) as f32).collect()
}

fn expdec(t: f64, tau: f64) -> f64 {
    (-t / tau).exp()
}

fn sine(f: f64, t: f64) -> f64 {
    (2.0 * PI * f * t).sin()
}

fn tri(f: f64, t: f64) -> f64 {
    (2.0 / PI) * sine(f, t).asin()
}

/// Phase-continuous linear frequency sweep.
fn sweep(f0: f64, f1: f64, dur: f64, t: f64) -> f64 {
    let clamped = t.min(dur);
    (2.0 * PI * (f0 * clamped + (f1 - f0) * clamped * clamped / (2.0 * dur))).sin()
}

/// Smooth raised-cosine fade-in so notes bloom without any click or startle.
fn smooth_attack(t: f64, attack_secs: f64) -> f64 {
    if t >= attack_secs || attack_secs <= 0.0 {
        1.0
    } else {
        0.5 - 0.5 * (PI * t / attack_secs).cos()
    }
}

/// Smooth bell-shaped envelope (cosine rise + exponential fade).
fn soft_env(t: f64, attack_secs: f64, decay_tau: f64) -> f64 {
    smooth_attack(t, attack_secs) * expdec(t, decay_tau)
}

/// Attack ramp + tail fade so nothing clicks.
fn apply_edges(buf: &mut [f32]) {
    apply_edges_ms(buf, 4.0, 14.0);
}

fn apply_edges_ms(buf: &mut [f32], head_ms: f64, tail_ms: f64) {
    let n = buf.len();
    if n == 0 {
        return;
    }
    let head = ((SR as f64 * head_ms / 1000.0) as usize).min(n);
    let tail = ((SR as f64 * tail_ms / 1000.0) as usize).min(n);
    for (i, sample) in buf[..head].iter_mut().enumerate() {
        let frac = i as f64 / head.max(1) as f64;
        *sample *= (0.5 - 0.5 * (PI * frac).cos()) as f32;
    }
    for i in 0..tail {
        let idx = n - 1 - i;
        let frac = i as f64 / tail.max(1) as f64;
        buf[idx] *= (0.5 - 0.5 * (PI * frac).cos()) as f32;
    }
}

fn normalize(buf: &mut [f32], peak: f32) {
    let max = buf.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    if max > 0.0 {
        let k = peak / max;
        for s in buf.iter_mut() {
            *s *= k;
        }
    }
}

fn mix_into(dst: &mut Vec<f32>, src: &[f32], offset_ms: u64, gain: f32) {
    let offset = (SR as u64 * offset_ms / 1000) as usize;
    if dst.len() < offset + src.len() {
        dst.resize(offset + src.len(), 0.0);
    }
    for (i, s) in src.iter().enumerate() {
        dst[offset + i] += s * gain;
    }
}

// ---------------------------------------------------------------------------
// Preset synthesis (6 presets × 6 events)
// ---------------------------------------------------------------------------

/// Render one event sound for the selected preset to a mono 44.1 kHz f32 buffer.
/// `SoundPreset::Silent` returns an empty buffer.
pub fn synth_event(preset: SoundPreset, event: SoundEvent) -> Vec<f32> {
    match preset {
        SoundPreset::Calm => synth_calm(event),
        SoundPreset::Smooth => synth_smooth(event),
        SoundPreset::Crystal => synth_crystal(event),
        SoundPreset::Minimal => synth_minimal(event),
        SoundPreset::Classic => synth(classic_chime(event)),
        SoundPreset::Silent => Vec::new(),
    }
}

fn classic_chime(event: SoundEvent) -> Chime {
    match event {
        SoundEvent::AgentStart => Chime::Glass,
        SoundEvent::AgentFinish => Chime::Marimba,
        SoundEvent::CommandStart => Chime::Droplet,
        SoundEvent::CommandEnd => Chime::DoubleTap,
        SoundEvent::PreEndWarning => Chime::Pulse,
        SoundEvent::BatteryLow => Chime::LowTone,
    }
}

/// Calm: very soft, warm low-mid tones with slow bloom and gentle fade — never startling.
fn synth_calm(event: SoundEvent) -> Vec<f32> {
    let (mut buf, peak) = match event {
        SoundEvent::AgentStart => {
            // Soft low-register C4 -> E4 warm bloom.
            let mut b = render(540, |t| {
                (sine(261.63, t) + 0.14 * sine(523.25, t)) * soft_env(t, 0.075, 0.24)
            });
            let second = render(560, |t| {
                (sine(329.63, t) + 0.10 * sine(659.25, t)) * soft_env(t, 0.085, 0.28)
            });
            mix_into(&mut b, &second, 150, 0.82);
            (b, 0.44)
        }
        SoundEvent::AgentFinish => {
            // Warm settling E4 -> B3 -> A3 whisper.
            let mut b = render(460, |t| {
                (sine(329.63, t) + 0.10 * sine(659.25, t)) * soft_env(t, 0.065, 0.22)
            });
            let second = render(620, |t| {
                (sine(220.0, t) + 0.12 * sine(440.0, t)) * soft_env(t, 0.085, 0.30)
            });
            mix_into(&mut b, &second, 175, 0.90);
            (b, 0.44)
        }
        SoundEvent::CommandStart => {
            // Soft warm D4 -> A4 open fifth pad.
            let mut b = render(480, |t| {
                (sine(293.66, t) + 0.12 * sine(587.33, t)) * soft_env(t, 0.060, 0.22)
            });
            let second = render(520, |t| {
                (sine(440.0, t) + 0.08 * sine(880.0, t)) * soft_env(t, 0.070, 0.25)
            });
            mix_into(&mut b, &second, 130, 0.72);
            (b, 0.44)
        }
        SoundEvent::CommandEnd => {
            // Soft descending G4 -> D4 cadence.
            let mut b = render(420, |t| {
                (sine(392.0, t) + 0.08 * sine(784.0, t)) * soft_env(t, 0.055, 0.20)
            });
            let second = render(560, |t| {
                (sine(293.66, t) + 0.12 * sine(587.33, t)) * soft_env(t, 0.070, 0.27)
            });
            mix_into(&mut b, &second, 145, 0.86);
            (b, 0.44)
        }
        SoundEvent::PreEndWarning => {
            // One slow, ultra-quiet low breath on B3.
            let b = render(720, |t| {
                (sine(246.94, t) + 0.10 * sine(493.88, t)) * soft_env(t, 0.110, 0.30)
            });
            (b, 0.36)
        }
        SoundEvent::BatteryLow => {
            // Two soft low-register swells (F3 -> D3).
            let mut b = render(460, |t| {
                (sine(174.61, t) + 0.16 * sine(349.23, t)) * soft_env(t, 0.065, 0.22)
            });
            let second = render(580, |t| {
                (sine(146.83, t) + 0.18 * sine(293.66, t)) * soft_env(t, 0.075, 0.28)
            });
            mix_into(&mut b, &second, 240, 0.92);
            (b, 0.48)
        }
    };
    normalize(&mut buf, peak);
    apply_edges_ms(&mut buf, 18.0, 40.0);
    buf
}

/// Smooth: gentle rising and falling legato tones.
fn synth_smooth(event: SoundEvent) -> Vec<f32> {
    let (mut buf, peak) = match event {
        SoundEvent::AgentStart => {
            let b = render(520, |t| {
                (sweep(329.63, 493.88, 0.34, t) + 0.16 * sweep(659.25, 987.77, 0.34, t))
                    * soft_env(t, 0.035, 0.22)
            });
            (b, 0.60)
        }
        SoundEvent::AgentFinish => {
            let b = render(560, |t| {
                (sweep(493.88, 329.63, 0.38, t) + 0.14 * sweep(987.77, 659.25, 0.38, t))
                    * soft_env(t, 0.035, 0.24)
            });
            (b, 0.60)
        }
        SoundEvent::CommandStart => {
            let mut b = render(360, |t| {
                sweep(392.0, 523.25, 0.24, t) * soft_env(t, 0.025, 0.16)
            });
            let tail = render(360, |t| {
                sine(587.33, t) * soft_env(t, 0.030, 0.16)
            });
            mix_into(&mut b, &tail, 150, 0.72);
            (b, 0.60)
        }
        SoundEvent::CommandEnd => {
            let mut b = render(340, |t| {
                sweep(587.33, 440.0, 0.22, t) * soft_env(t, 0.025, 0.15)
            });
            let tail = render(420, |t| {
                sine(349.23, t) * soft_env(t, 0.030, 0.19)
            });
            mix_into(&mut b, &tail, 150, 0.80);
            (b, 0.60)
        }
        SoundEvent::PreEndWarning => {
            let b = render(600, |t| {
                let f = 370.0 + 35.0 * (PI * (t / 0.6).min(1.0)).sin();
                sine(f, t) * soft_env(t, 0.060, 0.24)
            });
            (b, 0.46)
        }
        SoundEvent::BatteryLow => {
            let b = render(740, |t| {
                (0.8 * sweep(261.63, 155.56, 0.56, t) + 0.2 * tri(155.56, t))
                    * soft_env(t, 0.040, 0.30)
            });
            (b, 0.62)
        }
    };
    normalize(&mut buf, peak);
    apply_edges_ms(&mut buf, 10.0, 28.0);
    buf
}

/// Crystal: light, airy, glassy harmonics.
fn synth_crystal(event: SoundEvent) -> Vec<f32> {
    let (mut buf, peak) = match event {
        SoundEvent::AgentStart => {
            let mut b = render(540, |t| {
                (sine(880.0, t) + 0.35 * sine(1760.0, t) + 0.14 * sine(2637.0, t))
                    * soft_env(t, 0.012, 0.18)
            });
            let shimmer = render(560, |t| {
                (sine(1318.5, t) + 0.30 * sine(2637.0, t)) * soft_env(t, 0.016, 0.20)
            });
            mix_into(&mut b, &shimmer, 115, 0.72);
            (b, 0.56)
        }
        SoundEvent::AgentFinish => {
            let mut b = render(420, |t| {
                (sine(1318.5, t) + 0.25 * sine(2637.0, t)) * soft_env(t, 0.012, 0.15)
            });
            let mid = render(420, |t| {
                (sine(1046.5, t) + 0.22 * sine(2093.0, t)) * soft_env(t, 0.012, 0.16)
            });
            let low = render(560, |t| {
                (sine(783.99, t) + 0.25 * sine(1568.0, t)) * soft_env(t, 0.015, 0.22)
            });
            mix_into(&mut b, &mid, 95, 0.78);
            mix_into(&mut b, &low, 195, 0.85);
            (b, 0.56)
        }
        SoundEvent::CommandStart => {
            let b = render(480, |t| {
                (sine(1174.66, t) + 0.38 * sine(2349.32, t) + 0.12 * sine(3520.0, t))
                    * soft_env(t, 0.010, 0.15)
            });
            (b, 0.56)
        }
        SoundEvent::CommandEnd => {
            let mut b = render(360, |t| {
                (sine(1174.66, t) + 0.28 * sine(2349.32, t)) * soft_env(t, 0.010, 0.13)
            });
            let second = render(460, |t| {
                (sine(880.0, t) + 0.28 * sine(1760.0, t)) * soft_env(t, 0.012, 0.18)
            });
            mix_into(&mut b, &second, 105, 0.82);
            (b, 0.56)
        }
        SoundEvent::PreEndWarning => {
            let b = render(480, |t| {
                (sine(1567.98, t) + 0.20 * sine(3135.96, t)) * soft_env(t, 0.018, 0.17)
            });
            (b, 0.42)
        }
        SoundEvent::BatteryLow => {
            let mut b = render(420, |t| {
                (sine(523.25, t) + 0.30 * sine(1046.5, t)) * soft_env(t, 0.015, 0.18)
            });
            let second = render(560, |t| {
                (sine(392.0, t) + 0.25 * sine(784.0, t)) * soft_env(t, 0.018, 0.24)
            });
            mix_into(&mut b, &second, 190, 0.88);
            (b, 0.58)
        }
    };
    normalize(&mut buf, peak);
    apply_edges_ms(&mut buf, 5.0, 22.0);
    buf
}

/// Minimal: one quiet tactile tick (distinct pitch/cadence per event).
fn synth_minimal(event: SoundEvent) -> Vec<f32> {
    let (mut buf, peak) = match event {
        SoundEvent::AgentStart => {
            let b = render(65, |t| {
                (sine(540.0, t) + 0.18 * sine(1080.0, t)) * soft_env(t, 0.004, 0.018)
            });
            (b, 0.42)
        }
        SoundEvent::AgentFinish => {
            let b = render(75, |t| {
                (sine(380.0, t) + 0.15 * sine(760.0, t)) * soft_env(t, 0.004, 0.022)
            });
            (b, 0.42)
        }
        SoundEvent::CommandStart => {
            let b = render(58, |t| {
                (sine(720.0, t) + 0.15 * sine(1440.0, t)) * soft_env(t, 0.003, 0.015)
            });
            (b, 0.42)
        }
        SoundEvent::CommandEnd => {
            let b = render(65, |t| {
                (sine(440.0, t) + 0.12 * sine(880.0, t)) * soft_env(t, 0.004, 0.019)
            });
            (b, 0.42)
        }
        SoundEvent::PreEndWarning => {
            let mut b = render(52, |t| sine(480.0, t) * soft_env(t, 0.004, 0.014));
            let second = render(52, |t| sine(480.0, t) * soft_env(t, 0.004, 0.014));
            mix_into(&mut b, &second, 70, 0.70);
            (b, 0.34)
        }
        SoundEvent::BatteryLow => {
            let mut b = render(75, |t| sine(240.0, t) * soft_env(t, 0.005, 0.024));
            let second = render(95, |t| sine(180.0, t) * soft_env(t, 0.005, 0.030));
            mix_into(&mut b, &second, 110, 0.90);
            (b, 0.46)
        }
    };
    normalize(&mut buf, peak);
    apply_edges_ms(&mut buf, 2.0, 8.0);
    buf
}

// ---------------------------------------------------------------------------
// Legacy Classic chimes (retained for `SoundPreset::Classic` & `test_chime`)
// ---------------------------------------------------------------------------

/// Render one Classic chime to a mono f32 buffer.
pub fn synth(chime: Chime) -> Vec<f32> {
    let (mut buf, peak): (Vec<f32>, f32) = match chime {
        Chime::Glass => {
            let b = render(760, |t| {
                (sine(1180.0, t) + 0.45 * sine(1770.0, t) + 0.22 * sine(2640.0, t))
                    * expdec(t, 0.17)
            });
            (b, 0.85)
        }
        Chime::Droplet => {
            let b = render(340, |t| {
                sweep(1500.0, 680.0, 0.34, t) * expdec(t, 0.075)
                    + 0.25 * sine(400.0, t) * expdec(t, 0.05)
            });
            (b, 0.85)
        }
        Chime::Bell => {
            let b = render(1600, |t| {
                (sine(523.25, t)
                    + 0.5 * sine(1046.5, t)
                    + 0.28 * sine(1569.8, t)
                    + 0.14 * sine(2093.0, t))
                    * expdec(t, 0.55)
            });
            (b, 0.8)
        }
        Chime::Marimba => {
            let mut b = render(560, |t| tri(659.3, t) * expdec(t, 0.2));
            let second = render(420, |t| tri(987.8, t) * expdec(t, 0.16));
            mix_into(&mut b, &second, 130, 0.7);
            (b, 0.85)
        }
        Chime::Pulse => {
            let b = render(760, |t| {
                let am = 0.55 + 0.45 * ((2.0 * PI * 7.0 * t).sin() * 0.5 + 0.5);
                (sine(300.0, t) + 0.3 * sine(600.0, t)) * expdec(t, 0.45) * am
            });
            (b, 0.8)
        }
        Chime::Sparkle => {
            let mut b = Vec::new();
            for (i, f) in [1760.0, 2349.3, 3136.0].iter().enumerate() {
                let blip = render(110, |t| sine(*f, t) * expdec(t, 0.045));
                mix_into(&mut b, &blip, i as u64 * 85, 1.0);
            }
            (b, 0.8)
        }
        Chime::LowTone => {
            let b = render(950, |t| {
                (0.75 * sine(131.0, t) + 0.25 * tri(131.0, t)) * expdec(t, 0.34)
            });
            (b, 0.85)
        }
        Chime::DoubleTap => {
            let mut b = Vec::new();
            let tap = render(60, |t| sine(190.0, t) * expdec(t, 0.022));
            mix_into(&mut b, &tap, 0, 1.0);
            mix_into(&mut b, &tap, 105, 0.85);
            (b, 0.8)
        }
        Chime::Rise => {
            let b = render(620, |t| sweep(320.0, 1280.0, 0.4, t) * expdec(t, 0.32));
            (b, 0.85)
        }
        Chime::Fall => {
            let b = render(620, |t| sweep(1280.0, 320.0, 0.4, t) * expdec(t, 0.32));
            (b, 0.85)
        }
    };

    normalize(&mut buf, peak);
    apply_edges(&mut buf);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_chimes_render_audible_finite_samples() {
        for chime in Chime::ALL {
            let buf = synth(chime);
            assert!(!buf.is_empty(), "{} rendered nothing", chime.id());
            assert!(
                buf.iter().all(|s| s.is_finite()),
                "{} produced non-finite samples",
                chime.id()
            );
            let peak = buf.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            assert!(peak > 0.4, "{} too quiet ({peak})", chime.id());
            assert!(peak <= 1.0, "{} clips ({peak})", chime.id());
        }
    }

    #[test]
    fn durations_are_reasonable() {
        for chime in Chime::ALL {
            let ms = synth(chime).len() as f64 / SR as f64 * 1000.0;
            assert!((50.0..=2000.0).contains(&ms), "{} is {ms}ms", chime.id());
        }
    }

    #[test]
    fn every_non_silent_preset_renders_all_six_events_cleanly() {
        for preset in SoundPreset::ALL {
            for event in SoundEvent::ALL {
                let buf = synth_event(preset, event);
                if preset == SoundPreset::Silent {
                    assert!(buf.is_empty(), "Silent preset must produce empty buffer");
                    continue;
                }
                assert!(
                    !buf.is_empty(),
                    "{:?}/{:?} rendered empty",
                    preset,
                    event
                );
                assert!(
                    buf.iter().all(|s| s.is_finite()),
                    "{:?}/{:?} produced non-finite samples",
                    preset,
                    event
                );
                let peak = buf.iter().fold(0.0f32, |m, s| m.max(s.abs()));
                assert!(peak > 0.25, "{:?}/{:?} too quiet ({peak})", preset, event);
                assert!(peak <= 1.0, "{:?}/{:?} clips ({peak})", preset, event);
                let ms = buf.len() as f64 / SR as f64 * 1000.0;
                assert!(
                    (40.0..=1500.0).contains(&ms),
                    "{:?}/{:?} duration out of bounds ({ms}ms)",
                    preset,
                    event
                );
            }
        }
    }

    #[test]
    fn calm_is_softer_than_classic_and_minimal_is_brief() {
        let calm_peak = synth_event(SoundPreset::Calm, SoundEvent::AgentStart)
            .iter()
            .fold(0.0f32, |m, s| m.max(s.abs()));
        let classic_peak = synth_event(SoundPreset::Classic, SoundEvent::AgentStart)
            .iter()
            .fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(
            calm_peak < classic_peak,
            "Calm ({calm_peak}) must be softer than Classic ({classic_peak})"
        );

        let minimal_ms = synth_event(SoundPreset::Minimal, SoundEvent::AgentStart).len() as f64
            / SR as f64
            * 1000.0;
        assert!(minimal_ms < 100.0, "Minimal tick should be brief ({minimal_ms}ms)");
    }
}
