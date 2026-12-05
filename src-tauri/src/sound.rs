//! Synthesised studio-grade sound presets and chimes — zero audio assets ship with Ember.
//!
//! A single long-lived audio worker thread owns the output stream (cpal streams
//! are not `Send`) and plays whatever the rest of the app asks for. That means
//! sounds keep working while the window is minimised or hidden in the tray.
//!
//! Preset voices use physical acoustic modelling primitives (warm felt-piano
//! dual-detuned voices, Rhodes electric-piano tines, soft celesta bells,
//! muted wooden taps, one-pole low-pass filtering, subtle early-reflection room
//! air, and a perceptual volume curve) so notifications stay gentle and pleasant.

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

/// Map linear 0..=1 slider position onto a natural perceptual loudness curve.
pub fn perceptual_gain(volume: f32) -> f32 {
    let v = volume.clamp(0.0, 1.0);
    v.powf(1.7)
}

/// Kick the worker awake so the first real sound is not late.
pub fn warm_up() {
    let _ = sender();
}

/// Queue a legacy chime. Never blocks and never fails loudly.
pub fn play(chime: Chime, volume: f32) {
    let _ = sender().send(AudioCmd::PlayChime {
        chime,
        volume: perceptual_gain(volume),
    });
}

/// Queue a preset event sound. `SoundPreset::Silent` and zero volume are no-ops.
pub fn play_event(preset: SoundPreset, event: SoundEvent, volume: f32) {
    let gain = perceptual_gain(volume);
    if preset == SoundPreset::Silent || gain <= 0.001 {
        return;
    }
    let _ = sender().send(AudioCmd::PlayEvent {
        preset,
        event,
        volume: gain,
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
// Acoustic synthesis primitives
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

/// Phase-continuous linear frequency sweep (used by legacy Classic chimes).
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

fn soft_env(t: f64, attack_secs: f64, decay_tau: f64) -> f64 {
    smooth_attack(t, attack_secs) * expdec(t, decay_tau)
}

/// Two-pole warm low-pass filter to strip digital harshness.
fn lowpass(buf: &mut [f32], cutoff_hz: f64) {
    if buf.is_empty() || cutoff_hz <= 0.0 {
        return;
    }
    let dt = 1.0 / SR as f64;
    let rc = 1.0 / (2.0 * PI * cutoff_hz);
    let alpha = (dt / (rc + dt)) as f32;
    for _ in 0..2 {
        let mut y = 0.0f32;
        for s in buf.iter_mut() {
            y += alpha * (*s - y);
            *s = y;
        }
    }
}

/// Subtle multi-tap early reflections so tones sit in a natural quiet room
/// instead of sounding dry and synthetic.
fn add_room_air(buf: &mut Vec<f32>, wet: f32) {
    if buf.is_empty() || wet <= 0.0 {
        return;
    }
    let taps: [(u64, f32); 4] = [
        (21, 0.45 * wet),
        (37, 0.28 * wet),
        (58, 0.16 * wet),
        (86, 0.09 * wet),
    ];
    let tail_samples = (SR as u64 * 120 / 1000) as usize;
    let dry = buf.clone();
    buf.resize(dry.len() + tail_samples, 0.0);
    for (delay_ms, gain) in taps {
        let offset = (SR as u64 * delay_ms / 1000) as usize;
        for (i, &s) in dry.iter().enumerate() {
            if offset + i < buf.len() {
                buf[offset + i] += s * gain;
            }
        }
    }
}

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
// Acoustic voice builders
// ---------------------------------------------------------------------------

/// Warm felt-piano note: subtle dual-detuned fundamental + soft decaying 2nd harmonic.
fn felt_note(freq: f64, ms: u64, attack_secs: f64, decay_tau: f64) -> Vec<f32> {
    render(ms, |t| {
        let body = 0.55 * sine(freq, t) + 0.45 * sine(freq + 0.45, t);
        let warmth = 0.16 * sine(freq * 2.0, t) * expdec(t, decay_tau * 0.42);
        let hammer = 0.04 * sine(freq * 3.0, t) * expdec(t, 0.032);
        (body + warmth + hammer) * soft_env(t, attack_secs, decay_tau)
    })
}

/// Silky Rhodes electric-piano note: smooth body + subtle bell tine + gentle tremolo glow.
fn rhodes_note(freq: f64, ms: u64, decay_tau: f64) -> Vec<f32> {
    render(ms, |t| {
        let glow = 0.94 + 0.06 * sine(3.4, t);
        let fundamental = 0.56 * sine(freq, t) + 0.44 * sine(freq + 0.55, t);
        let tine = 0.20 * sine(freq * 2.0, t) * expdec(t, decay_tau * 0.35)
            + 0.07 * sine(freq * 3.0, t) * expdec(t, 0.045);
        (fundamental + tine) * glow * soft_env(t, 0.016, decay_tau)
    })
}

/// Delicate celesta / water-glass note in the pleasant mid-high sweet spot (never shrill).
fn celesta_note(freq: f64, ms: u64, decay_tau: f64) -> Vec<f32> {
    render(ms, |t| {
        let body = 0.58 * sine(freq, t) + 0.42 * sine(freq + 0.7, t);
        let overtone = 0.18 * sine(freq * 2.0, t) * expdec(t, decay_tau * 0.32)
            + 0.05 * sine(freq * 3.0, t) * expdec(t, 0.040);
        (body + overtone) * soft_env(t, 0.010, decay_tau)
    })
}

/// Physical muted woodblock / bamboo tap: fast natural membrane settle, never beepy.
fn wood_tap(body_hz: f64, ms: u64) -> Vec<f32> {
    render(ms, |t| {
        // Exponential pitch settle from +14% down to body_hz over ~7ms (like struck wood).
        let tau_p = 0.007;
        let phase = 2.0 * PI * (body_hz * t + body_hz * 0.14 * tau_p * (1.0 - (-t / tau_p).exp()));
        let body = phase.sin() * expdec(t, 0.017);
        let knock = 0.22 * sine(body_hz * 2.42, t) * expdec(t, 0.0055);
        (body + knock) * smooth_attack(t, 0.0018)
    })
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

/// Calm (Default): soft felt piano notes in warm D-major pentatonic — never startling.
fn synth_calm(event: SoundEvent) -> Vec<f32> {
    let mut buf = Vec::new();
    let peak = match event {
        SoundEvent::AgentStart => {
            // Soft warm D4 -> A4 open fifth bloom.
            mix_into(&mut buf, &felt_note(293.66, 460, 0.028, 0.22), 0, 1.0);
            mix_into(&mut buf, &felt_note(440.00, 560, 0.032, 0.26), 115, 0.85);
            0.30
        }
        SoundEvent::AgentFinish => {
            // Soft settling A4 -> F#4 -> D4 felt cadence.
            mix_into(&mut buf, &felt_note(440.00, 360, 0.024, 0.18), 0, 0.86);
            mix_into(&mut buf, &felt_note(369.99, 400, 0.026, 0.20), 105, 0.88);
            mix_into(&mut buf, &felt_note(293.66, 580, 0.030, 0.28), 210, 1.0);
            0.30
        }
        SoundEvent::CommandStart => {
            // Warm E4 -> B4 open fifth.
            mix_into(&mut buf, &felt_note(329.63, 420, 0.024, 0.20), 0, 1.0);
            mix_into(&mut buf, &felt_note(493.88, 520, 0.028, 0.24), 105, 0.82);
            0.30
        }
        SoundEvent::CommandEnd => {
            // Gentle resolving B4 -> E4.
            mix_into(&mut buf, &felt_note(493.88, 360, 0.024, 0.18), 0, 0.82);
            mix_into(&mut buf, &felt_note(329.63, 540, 0.028, 0.26), 115, 1.0);
            0.30
        }
        SoundEvent::PreEndWarning => {
            // Single tender warm F#4 felt note.
            mix_into(&mut buf, &felt_note(369.99, 540, 0.036, 0.25), 0, 1.0);
            0.26
        }
        SoundEvent::BatteryLow => {
            // Gentle muted low D3 -> A2.
            mix_into(&mut buf, &felt_note(196.00, 420, 0.030, 0.20), 0, 0.95);
            mix_into(&mut buf, &felt_note(146.83, 580, 0.035, 0.27), 180, 1.0);
            0.32
        }
    };
    add_room_air(&mut buf, 0.22);
    lowpass(&mut buf, 1150.0);
    normalize(&mut buf, peak);
    apply_edges_ms(&mut buf, 10.0, 45.0);
    buf
}

/// Smooth: silky rolled Rhodes electric-piano intervals with a warm studio glow.
fn synth_smooth(event: SoundEvent) -> Vec<f32> {
    let mut buf = Vec::new();
    let peak = match event {
        SoundEvent::AgentStart => {
            // Rolled C4 -> E4 -> G4 soft major triad.
            mix_into(&mut buf, &rhodes_note(261.63, 480, 0.22), 0, 0.88);
            mix_into(&mut buf, &rhodes_note(329.63, 480, 0.23), 70, 0.92);
            mix_into(&mut buf, &rhodes_note(392.00, 560, 0.27), 140, 1.0);
            0.34
        }
        SoundEvent::AgentFinish => {
            // Soft settling G4 -> D4 -> C4.
            mix_into(&mut buf, &rhodes_note(392.00, 380, 0.18), 0, 0.86);
            mix_into(&mut buf, &rhodes_note(293.66, 400, 0.20), 85, 0.90);
            mix_into(&mut buf, &rhodes_note(261.63, 560, 0.27), 170, 1.0);
            0.34
        }
        SoundEvent::CommandStart => {
            // Silky F4 -> C5 lift.
            mix_into(&mut buf, &rhodes_note(349.23, 420, 0.20), 0, 0.95);
            mix_into(&mut buf, &rhodes_note(523.25, 520, 0.25), 95, 0.88);
            0.34
        }
        SoundEvent::CommandEnd => {
            // Silky C5 -> G4 release.
            mix_into(&mut buf, &rhodes_note(523.25, 360, 0.18), 0, 0.86);
            mix_into(&mut buf, &rhodes_note(392.00, 520, 0.26), 100, 1.0);
            0.34
        }
        SoundEvent::PreEndWarning => {
            // Delicate A4 -> G4 warm nudge.
            mix_into(&mut buf, &rhodes_note(440.00, 340, 0.16), 0, 0.84);
            mix_into(&mut buf, &rhodes_note(392.00, 480, 0.22), 115, 0.92);
            0.28
        }
        SoundEvent::BatteryLow => {
            // Warm Rhodes E3 -> C3 low cadence.
            mix_into(&mut buf, &rhodes_note(220.00, 420, 0.20), 0, 0.92);
            mix_into(&mut buf, &rhodes_note(164.81, 580, 0.28), 165, 1.0);
            0.36
        }
    };
    add_room_air(&mut buf, 0.24);
    lowpass(&mut buf, 1450.0);
    normalize(&mut buf, peak);
    apply_edges_ms(&mut buf, 8.0, 42.0);
    buf
}

/// Crystal: airy celesta bell tones in a pleasant mid-high sweet spot (light, never shrill).
fn synth_crystal(event: SoundEvent) -> Vec<f32> {
    let mut buf = Vec::new();
    let peak = match event {
        SoundEvent::AgentStart => {
            // Airy D5 -> A5 shimmer.
            mix_into(&mut buf, &celesta_note(587.33, 420, 0.19), 0, 1.0);
            mix_into(&mut buf, &celesta_note(880.00, 520, 0.23), 90, 0.78);
            0.32
        }
        SoundEvent::AgentFinish => {
            // Gentle falling A5 -> F#5 -> D5 dewdrop.
            mix_into(&mut buf, &celesta_note(880.00, 320, 0.15), 0, 0.72);
            mix_into(&mut buf, &celesta_note(739.99, 360, 0.17), 85, 0.84);
            mix_into(&mut buf, &celesta_note(587.33, 520, 0.24), 175, 1.0);
            0.32
        }
        SoundEvent::CommandStart => {
            // Clean celesta E5 -> B5 pair.
            mix_into(&mut buf, &celesta_note(659.25, 380, 0.17), 0, 0.96);
            mix_into(&mut buf, &celesta_note(987.77, 460, 0.20), 85, 0.72);
            0.32
        }
        SoundEvent::CommandEnd => {
            // Soft B5 -> E5 fade.
            mix_into(&mut buf, &celesta_note(987.77, 300, 0.14), 0, 0.72);
            mix_into(&mut buf, &celesta_note(659.25, 480, 0.22), 95, 1.0);
            0.32
        }
        SoundEvent::PreEndWarning => {
            // Single delicate G5 glass chime.
            mix_into(&mut buf, &celesta_note(783.99, 480, 0.21), 0, 1.0);
            0.27
        }
        SoundEvent::BatteryLow => {
            // Mellow hollow glass D4 -> A3.
            mix_into(&mut buf, &celesta_note(329.63, 380, 0.18), 0, 0.92);
            mix_into(&mut buf, &celesta_note(246.94, 520, 0.25), 155, 1.0);
            0.34
        }
    };
    add_room_air(&mut buf, 0.26);
    lowpass(&mut buf, 2200.0);
    normalize(&mut buf, peak);
    apply_edges_ms(&mut buf, 6.0, 36.0);
    buf
}

/// Minimal: quiet tactile muted wooden taps (like macOS/Linear clicks — never beepy).
fn synth_minimal(event: SoundEvent) -> Vec<f32> {
    let mut buf = Vec::new();
    let peak = match event {
        SoundEvent::AgentStart => {
            mix_into(&mut buf, &wood_tap(430.0, 80), 0, 1.0);
            0.30
        }
        SoundEvent::AgentFinish => {
            mix_into(&mut buf, &wood_tap(315.0, 88), 0, 1.0);
            0.30
        }
        SoundEvent::CommandStart => {
            mix_into(&mut buf, &wood_tap(420.0, 72), 0, 0.85);
            mix_into(&mut buf, &wood_tap(530.0, 76), 62, 1.0);
            0.30
        }
        SoundEvent::CommandEnd => {
            mix_into(&mut buf, &wood_tap(440.0, 72), 0, 0.85);
            mix_into(&mut buf, &wood_tap(320.0, 82), 62, 1.0);
            0.30
        }
        SoundEvent::PreEndWarning => {
            mix_into(&mut buf, &wood_tap(370.0, 70), 0, 0.88);
            mix_into(&mut buf, &wood_tap(370.0, 70), 82, 0.65);
            0.26
        }
        SoundEvent::BatteryLow => {
            mix_into(&mut buf, &wood_tap(235.0, 88), 0, 0.92);
            mix_into(&mut buf, &wood_tap(185.0, 102), 105, 1.0);
            0.34
        }
    };
    add_room_air(&mut buf, 0.12);
    lowpass(&mut buf, 1150.0);
    normalize(&mut buf, peak);
    apply_edges_ms(&mut buf, 2.0, 16.0);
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
                assert!(peak > 0.20, "{:?}/{:?} too quiet ({peak})", preset, event);
                assert!(peak <= 1.0, "{:?}/{:?} clips ({peak})", preset, event);
                let ms = buf.len() as f64 / SR as f64 * 1000.0;
                assert!(
                    (50.0..=1500.0).contains(&ms),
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
            calm_peak < classic_peak * 0.5,
            "Calm ({calm_peak}) must be noticeably softer than Classic ({classic_peak})"
        );

        let minimal_ms = synth_event(SoundPreset::Minimal, SoundEvent::AgentStart).len() as f64
            / SR as f64
            * 1000.0;
        assert!(
            minimal_ms < 250.0,
            "Minimal wooden tap should be brief ({minimal_ms}ms)"
        );
    }

    #[test]
    fn perceptual_volume_curve_is_monotonic_and_gentle_at_midpoint() {
        assert_eq!(perceptual_gain(0.0), 0.0);
        assert_eq!(perceptual_gain(1.0), 1.0);
        let mid = perceptual_gain(0.5);
        assert!(mid > 0.25 && mid < 0.40, "mid gain={mid}");
    }
}
