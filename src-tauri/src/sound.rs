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
    add_room_air_ms(buf, wet, 120);
}

fn add_room_air_ms(buf: &mut Vec<f32>, wet: f32, tail_ms: u64) {
    if buf.is_empty() || wet <= 0.0 {
        return;
    }
    let taps: [(u64, f32); 4] = [
        (21, 0.45 * wet),
        (37, 0.28 * wet),
        (58, 0.16 * wet),
        (86, 0.09 * wet),
    ];
    let tail_samples = (SR as u64 * tail_ms / 1000) as usize;
    let dry = buf.clone();
    buf.resize(dry.len() + tail_samples, 0.0);
    for (delay_ms, gain) in taps {
        if delay_ms > tail_ms {
            continue;
        }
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

/// Warm muted felt-piano note: intimate low-mid dual-detuned fundamental + soft decaying 2nd harmonic.
fn felt_note(freq: f64, ms: u64, attack_secs: f64, decay_tau: f64) -> Vec<f32> {
    render(ms, |t| {
        let body = 0.56 * sine(freq, t) + 0.44 * sine(freq + 0.35, t);
        let warmth = 0.14 * sine(freq * 2.0, t) * expdec(t, decay_tau * 0.38);
        let felt_thump = 0.03 * sine(freq * 3.0, t) * expdec(t, 0.025);
        (body + warmth + felt_thump) * soft_env(t, attack_secs, decay_tau)
    })
}

/// Lush velvet ambient pad voice: slow breathy swell with soft chorus shimmer (zero struck attack).
fn velvet_pad_note(freq: f64, ms: u64, attack_secs: f64, decay_tau: f64) -> Vec<f32> {
    render(ms, |t| {
        let shimmer = 0.93 + 0.07 * sine(2.2, t);
        let choir = 0.44 * sine(freq, t)
            + 0.29 * sine(freq - 0.65, t)
            + 0.27 * sine(freq + 0.72, t);
        let sub = 0.15 * tri(freq * 0.5, t) * expdec(t, decay_tau * 1.15);
        let silk = 0.09 * sine(freq * 2.0, t) * expdec(t, decay_tau * 0.65);
        // Slow raised-cosine bloom into a warm floating tail.
        let bloom = smooth_attack(t, attack_secs);
        let release = expdec((t - attack_secs * 0.6).max(0.0), decay_tau);
        (choir + sub + silk) * shimmer * bloom * release
    })
}

/// Translucent kalimba / water-crystal droplet: crisp delicate pluck with airy glass harmonic.
fn crystal_drop(freq: f64, ms: u64, decay_tau: f64) -> Vec<f32> {
    render(ms, |t| {
        let body = 0.60 * sine(freq, t) + 0.40 * sine(freq + 0.85, t);
        // Subtle vibraphone/glass modal overtone (2.756x) that sparkles briefly without harshness.
        let air = 0.11 * sine(freq * 2.0, t) * expdec(t, decay_tau * 0.36)
            + 0.045 * sine(freq * 2.756, t) * expdec(t, 0.024);
        (body + air) * soft_env(t, 0.0045, decay_tau)
    })
}

/// Refined tactile rosewood / muted marimba tap: clean hollow body with smooth pitch settle.
fn wood_tap(body_hz: f64, ms: u64) -> Vec<f32> {
    render(ms, |t| {
        let tau_p = 0.0055;
        let phase = 2.0 * PI * (body_hz * t + body_hz * 0.11 * tau_p * (1.0 - (-t / tau_p).exp()));
        let body = phase.sin() * expdec(t, 0.022);
        let cavity = 0.24 * sine(body_hz * 1.58, t) * expdec(t, 0.011);
        let mallet = 0.11 * sine(body_hz * 2.85, t) * expdec(t, 0.0038);
        (body + cavity + mallet) * smooth_attack(t, 0.0014)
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

/// Calm (Default): intimate muted felt piano in warm C-major — soft, cozy, never startling.
fn synth_calm(event: SoundEvent) -> Vec<f32> {
    let mut buf = Vec::new();
    let peak = match event {
        SoundEvent::AgentStart => {
            // Intimate warm C4 -> G4 felt-piano fifth.
            mix_into(&mut buf, &felt_note(261.63, 460, 0.030, 0.23), 0, 1.0);
            mix_into(&mut buf, &felt_note(392.00, 560, 0.034, 0.26), 135, 0.84);
            0.30
        }
        SoundEvent::AgentFinish => {
            // Soft settling G4 -> E4 -> C4 felt cadence.
            mix_into(&mut buf, &felt_note(392.00, 350, 0.026, 0.18), 0, 0.84);
            mix_into(&mut buf, &felt_note(329.63, 390, 0.028, 0.20), 115, 0.88);
            mix_into(&mut buf, &felt_note(261.63, 560, 0.032, 0.28), 230, 1.0);
            0.30
        }
        SoundEvent::CommandStart => {
            // Warm D4 -> A4 open fifth.
            mix_into(&mut buf, &felt_note(293.66, 420, 0.026, 0.21), 0, 1.0);
            mix_into(&mut buf, &felt_note(440.00, 520, 0.030, 0.24), 120, 0.82);
            0.30
        }
        SoundEvent::CommandEnd => {
            // Gentle resolving A4 -> D4.
            mix_into(&mut buf, &felt_note(440.00, 350, 0.026, 0.18), 0, 0.82);
            mix_into(&mut buf, &felt_note(293.66, 540, 0.030, 0.26), 125, 1.0);
            0.30
        }
        SoundEvent::PreEndWarning => {
            // Single tender warm E4 felt note.
            mix_into(&mut buf, &felt_note(329.63, 540, 0.038, 0.25), 0, 1.0);
            0.26
        }
        SoundEvent::BatteryLow => {
            // Gentle muted low G3 -> C3.
            mix_into(&mut buf, &felt_note(196.00, 420, 0.032, 0.20), 0, 0.95);
            mix_into(&mut buf, &felt_note(130.81, 580, 0.036, 0.27), 185, 1.0);
            0.32
        }
    };
    add_room_air(&mut buf, 0.20);
    lowpass(&mut buf, 920.0);
    normalize(&mut buf, peak);
    apply_edges_ms(&mut buf, 10.0, 48.0);
    buf
}

/// Smooth: lush velvet ambient chordal swell — breathy and floating (distinct from struck piano).
fn synth_smooth(event: SoundEvent) -> Vec<f32> {
    let mut buf = Vec::new();
    let peak = match event {
        SoundEvent::AgentStart => {
            // Floating Fmaj9 velvet pad chord blooming as one warm wave.
            mix_into(&mut buf, &velvet_pad_note(174.61, 680, 0.085, 0.30), 0, 0.72);
            mix_into(&mut buf, &velvet_pad_note(261.63, 700, 0.090, 0.31), 18, 0.90);
            mix_into(&mut buf, &velvet_pad_note(392.00, 720, 0.095, 0.32), 38, 0.82);
            mix_into(&mut buf, &velvet_pad_note(440.00, 720, 0.105, 0.32), 56, 0.68);
            0.32
        }
        SoundEvent::AgentFinish => {
            // Soft sus4 -> major velvet exhale.
            mix_into(&mut buf, &velvet_pad_note(293.66, 460, 0.065, 0.20), 0, 0.78);
            mix_into(&mut buf, &velvet_pad_note(392.00, 460, 0.065, 0.20), 14, 0.72);
            mix_into(&mut buf, &velvet_pad_note(261.63, 660, 0.085, 0.30), 150, 0.95);
            mix_into(&mut buf, &velvet_pad_note(329.63, 660, 0.090, 0.30), 165, 0.76);
            0.32
        }
        SoundEvent::CommandStart => {
            // Open G-add9 ambient lift.
            mix_into(&mut buf, &velvet_pad_note(196.00, 620, 0.075, 0.26), 0, 0.78);
            mix_into(&mut buf, &velvet_pad_note(293.66, 650, 0.085, 0.28), 24, 0.90);
            mix_into(&mut buf, &velvet_pad_note(493.88, 660, 0.095, 0.29), 48, 0.66);
            0.32
        }
        SoundEvent::CommandEnd => {
            // Gentle descending velvet settle.
            mix_into(&mut buf, &velvet_pad_note(392.00, 460, 0.065, 0.20), 0, 0.78);
            mix_into(&mut buf, &velvet_pad_note(293.66, 620, 0.080, 0.28), 120, 0.92);
            mix_into(&mut buf, &velvet_pad_note(196.00, 640, 0.085, 0.29), 135, 0.80);
            0.32
        }
        SoundEvent::PreEndWarning => {
            // Soft breathing warm third swell.
            mix_into(&mut buf, &velvet_pad_note(261.63, 600, 0.095, 0.26), 0, 0.88);
            mix_into(&mut buf, &velvet_pad_note(329.63, 600, 0.105, 0.26), 24, 0.72);
            0.27
        }
        SoundEvent::BatteryLow => {
            // Deep warm cello-like velvet swell.
            mix_into(&mut buf, &velvet_pad_note(196.00, 520, 0.080, 0.24), 0, 0.86);
            mix_into(&mut buf, &velvet_pad_note(130.81, 680, 0.095, 0.30), 150, 1.0);
            0.34
        }
    };
    add_room_air(&mut buf, 0.30);
    lowpass(&mut buf, 1200.0);
    normalize(&mut buf, peak);
    apply_edges_ms(&mut buf, 14.0, 56.0);
    buf
}

/// Crystal: delicate translucent 3-note kalimba/water-chime cascades (distinct from Classic's heavy bell).
fn synth_crystal(event: SoundEvent) -> Vec<f32> {
    let mut buf = Vec::new();
    let peak = match event {
        SoundEvent::AgentStart => {
            // Delicate sparkling upward E5 -> B5 -> F#6 crystal arpeggio.
            mix_into(&mut buf, &crystal_drop(659.25, 340, 0.14), 0, 0.95);
            mix_into(&mut buf, &crystal_drop(987.77, 380, 0.16), 65, 0.78);
            mix_into(&mut buf, &crystal_drop(1479.98, 460, 0.20), 130, 0.54);
            0.29
        }
        SoundEvent::AgentFinish => {
            // Graceful falling F#6 -> B5 -> E5 dewdrop cascade.
            mix_into(&mut buf, &crystal_drop(1479.98, 280, 0.12), 0, 0.52);
            mix_into(&mut buf, &crystal_drop(987.77, 340, 0.15), 68, 0.76);
            mix_into(&mut buf, &crystal_drop(659.25, 480, 0.21), 138, 1.0);
            0.29
        }
        SoundEvent::CommandStart => {
            // Translucent D5 -> A5 -> E6 wind-chime triad.
            mix_into(&mut buf, &crystal_drop(587.33, 320, 0.13), 0, 0.95);
            mix_into(&mut buf, &crystal_drop(880.00, 360, 0.15), 58, 0.78);
            mix_into(&mut buf, &crystal_drop(1318.51, 440, 0.19), 116, 0.56);
            0.29
        }
        SoundEvent::CommandEnd => {
            // Falling E6 -> A5 -> D5 crystal release.
            mix_into(&mut buf, &crystal_drop(1318.51, 260, 0.11), 0, 0.54);
            mix_into(&mut buf, &crystal_drop(880.00, 320, 0.14), 62, 0.76);
            mix_into(&mut buf, &crystal_drop(587.33, 460, 0.20), 126, 1.0);
            0.29
        }
        SoundEvent::PreEndWarning => {
            // Paired airy G5 -> D6 shimmer.
            mix_into(&mut buf, &crystal_drop(783.99, 340, 0.15), 0, 0.92);
            mix_into(&mut buf, &crystal_drop(1174.66, 420, 0.18), 85, 0.62);
            0.26
        }
        SoundEvent::BatteryLow => {
            // Mellow hollow glass E4 -> B3.
            mix_into(&mut buf, &crystal_drop(329.63, 380, 0.17), 0, 0.92);
            mix_into(&mut buf, &crystal_drop(246.94, 520, 0.24), 150, 1.0);
            0.31
        }
    };
    add_room_air(&mut buf, 0.30);
    lowpass(&mut buf, 2900.0);
    normalize(&mut buf, peak);
    apply_edges_ms(&mut buf, 4.0, 38.0);
    buf
}

/// Minimal: refined tactile rosewood micro-taps — crisp, warm, and ultra-brief.
fn synth_minimal(event: SoundEvent) -> Vec<f32> {
    let mut buf = Vec::new();
    let peak = match event {
        SoundEvent::AgentStart => {
            // Crisp rising double rosewood tap (light lead -> clean focus).
            mix_into(&mut buf, &wood_tap(385.0, 66), 0, 0.72);
            mix_into(&mut buf, &wood_tap(515.0, 72), 44, 1.0);
            0.30
        }
        SoundEvent::AgentFinish => {
            // Single warm settling rosewood tap.
            mix_into(&mut buf, &wood_tap(325.0, 86), 0, 1.0);
            0.30
        }
        SoundEvent::CommandStart => {
            mix_into(&mut buf, &wood_tap(435.0, 64), 0, 0.78);
            mix_into(&mut buf, &wood_tap(585.0, 70), 48, 1.0);
            0.30
        }
        SoundEvent::CommandEnd => {
            mix_into(&mut buf, &wood_tap(465.0, 64), 0, 0.80);
            mix_into(&mut buf, &wood_tap(330.0, 78), 52, 1.0);
            0.30
        }
        SoundEvent::PreEndWarning => {
            mix_into(&mut buf, &wood_tap(380.0, 64), 0, 0.88);
            mix_into(&mut buf, &wood_tap(380.0, 64), 76, 0.62);
            0.26
        }
        SoundEvent::BatteryLow => {
            mix_into(&mut buf, &wood_tap(240.0, 84), 0, 0.92);
            mix_into(&mut buf, &wood_tap(180.0, 96), 95, 1.0);
            0.34
        }
    };
    add_room_air_ms(&mut buf, 0.11, 70);
    lowpass(&mut buf, 1500.0);
    normalize(&mut buf, peak);
    apply_edges_ms(&mut buf, 1.5, 14.0);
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
