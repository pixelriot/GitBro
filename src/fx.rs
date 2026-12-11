//! Thin compositor: Rune draws the UI, and effect slots get a rune-fx layer.
//!
//! `FIELD` is a still Bayer dither in the Omarchy palette, used on the welcome and
//! "not a repository" screens. It does not read the backdrop. The other marks are the
//! feedback effects of `effects.rs`: a shimmer while an operation runs, and one-shots.

use std::collections::HashMap;

use rune::compose::{Compositor, DeviceKey, Frame};
use rune::render::KIND_EFFECT;
use rune_fx::{
    DitherParams, DitherPattern, FillInput, Fx, FxFrame, FxLayer, FxOptions, FxRenderer, FxSlot,
    GlowParams, GlowStyle, PulseParams, PulseStyle, Shape, ShimmerParams, SparkleParams, Stops,
    rgb,
};

use crate::GitBro;
use crate::effects::{MARK_HEAD, ShotKind};

pub(crate) const FIELD: u32 = 1;

struct Gpu {
    key: DeviceKey,
    format: wgpu::TextureFormat,
    fx: FxRenderer,
}

#[derive(Default)]
pub(crate) struct Gfx {
    gpu: Option<Gpu>,
    live: bool,
    /// Start of each shot on the render clock, by shot id.
    stamps: HashMap<u32, f32>,
}

#[derive(Clone, Copy)]
struct Slot {
    index: u32,
    rect: [f32; 4],
    scale: f32,
    clip: [f32; 4],
    fade: [u32; 4],
    mark: u32,
}

impl Compositor<GitBro> for Gfx {
    fn animating(&self) -> bool {
        self.live
    }

    fn render(&mut self, f: &mut Frame<'_, GitBro>) {
        let key = f.device_key();
        let format = f.format;
        let fresh = self
            .gpu
            .as_ref()
            .is_none_or(|g| g.key != key || g.format != format);
        if fresh {
            self.gpu = Some(Gpu {
                key,
                format,
                fx: FxRenderer::new(f.device, format, FxOptions { dither: true }),
            });
        }
        let t = f.rt.t as f32;
        let reduced = f.rt.reduced_motion;
        let slots = slots_of(f);
        let (slots, layers, pending) = layers_of(&slots, &f.rt.state, t, reduced, &mut self.stamps);
        let live = {
            let gpu = self.gpu.as_mut().unwrap();
            gpu.fx.set_srgb_blend(f.srgb_blend());
            gpu.fx
                .add_format(f.device, wgpu::TextureFormat::Rgba16Float);

            let placements: Vec<FxSlot> = slots
                .iter()
                .map(|s| FxSlot::default().scale(s.scale).clip(s.clip, s.fade))
                .collect();
            let live = pending || layers.iter().any(|l| l.is_animating());
            gpu.fx.prepare_with_slots(
                f.device,
                f.queue,
                &FxFrame {
                    viewport: [f.size.0, f.size.1],
                    scale: 1.0,
                    layers: &layers,
                    backdrop: None,
                    sources: &[],
                },
                &placements,
            );

            let clear = f.rt.clear_color();
            f.ui.prepare(
                f.device,
                f.queue,
                &mut f.rt.text.atlas,
                &f.rt.instances,
                f.size,
            );
            let fx = &gpu.fx;
            f.ui.draw_with(f.encoder, f.target, clear, &mut |pass, site| {
                for (k, s) in slots.iter().enumerate() {
                    if s.index == site.index {
                        fx.draw_layer_in(pass, site.format, site.origin, k);
                    }
                }
            });
            live
        };
        self.live = live;
    }
}

fn slots_of(f: &Frame<'_, GitBro>) -> Vec<Slot> {
    f.rt.instances
        .iter()
        .enumerate()
        .filter(|(_, i)| i.params[1] == KIND_EFFECT)
        .map(|(n, i)| Slot {
            index: n as u32,
            rect: i.rect,
            scale: i.params[3],
            clip: i.clip,
            fade: i.fade,
            mark: f.rt.marks.get(n).copied().unwrap_or(0),
        })
        .collect()
}

/// How long each kind of shot draws.
fn life(kind: ShotKind) -> f32 {
    match kind {
        ShotKind::Ripple => 0.9,
        ShotKind::Sparkles => sparkles(0, 0.0).burst_life() + 0.1,
        ShotKind::Error => 2.4,
        ShotKind::HeadGlow => 2.8,
    }
}

/// Light that switches on fast and cools down exponentially.
fn heat(age: f32, attack: f32, cool: f32) -> f32 {
    if age < attack {
        age / attack
    } else {
        (-(age - attack) / cool).exp()
    }
}

fn sparkles(color: u32, t0: f32) -> SparkleParams {
    SparkleParams {
        color: rgb(color),
        count: 10,
        life: 0.9,
        size: 7.0,
        intensity: 1.2,
        margin: 18.0,
        burst: Some(t0),
    }
}

/// Mixes two 0xRRGGBB colours.
fn mix(a: u32, b: u32, k: f32) -> u32 {
    let ch = |c: u32, s: u32| ((c >> s) & 0xff) as f32;
    let m = |s: u32| ((ch(a, s) * (1.0 - k) + ch(b, s) * k).round() as u32).min(255) << s;
    m(16) | m(8) | m(0)
}

/// Builds the layers for this frame. Also says whether a shot still waits to finish, since a
/// cooling glow is not "animating" by itself.
fn layers_of(
    slots: &[Slot],
    state: &GitBro,
    t: f32,
    reduced: bool,
    stamps: &mut HashMap<u32, f32>,
) -> (Vec<Slot>, Vec<FxLayer>, bool) {
    let theme = state.fx_theme();
    let e = &state.effects;
    stamps.retain(|id, _| e.shots.iter().any(|s| s.id == *id));
    for shot in &e.shots {
        stamps.entry(shot.id).or_insert(t);
    }
    let pending = e.shots.iter().any(|s| t - stamps[&s.id] < life(s.kind));

    let mut kept = Vec::new();
    let mut layers = Vec::new();
    for slot in slots {
        let k = slot.scale.max(0.001);
        let [x, y, w, h] = slot.rect.map(|v| v / k);
        let rect = Shape::rounded(x, y, w, h, 0.0);
        let mut add = |layer: FxLayer| {
            kept.push(*slot);
            layers.push(layer.reduced(reduced));
        };
        if slot.mark == FIELD {
            add(Fx::fill(field_dither(theme)).on(rect).at(t));
        }
        if e.shimmering(slot.mark, state.busy_for_fx()) {
            add(Fx::shimmer(ShimmerParams {
                color: rgb(0xffffff),
                period: 1.3,
                band: 34.0,
                intensity: 0.28,
                pause: 0.15,
                ..Default::default()
            })
            .on(rect)
            .over()
            .at(t));
        }
        for shot in e.shots.iter().filter(|s| s.mark == slot.mark) {
            let t0 = stamps[&shot.id];
            let age = t - t0;
            if age > life(shot.kind) {
                continue;
            }
            let layer = match shot.kind {
                ShotKind::Ripple => Fx::pulse(PulseParams {
                    style: PulseStyle::Ripple {
                        at: [x + w * 0.5, y + h * 0.5],
                    },
                    color: rgb(theme.green),
                    core: rgb(mix(theme.green, 0xffffff, 0.7)),
                    t0,
                    duration: 0.8,
                    width: 3.0,
                    intensity: 1.6,
                    ..Default::default()
                })
                .on(rect)
                .over(),
                ShotKind::Sparkles => Fx::sparkles(sparkles(mix(theme.green, 0xffffff, 0.4), t0))
                    .on(rect)
                    .seed(shot.id),
                ShotKind::Error => Fx::glow(GlowParams {
                    style: GlowStyle::Soft,
                    color: rgb(theme.red),
                    core: rgb(mix(theme.red, 0xffffff, 0.5)),
                    radius: 16.0,
                    intensity: 1.4,
                    heat: heat(age, 0.08, 0.7),
                    ..Default::default()
                })
                .on(rect),
                ShotKind::HeadGlow => {
                    debug_assert_eq!(slot.mark, MARK_HEAD);
                    let r = w.min(h) * 0.5;
                    let node = Shape::circle(x + w * 0.5, y + h * 0.5, r * 0.4);
                    // Two layers: a neon halo that cools, and a spray of sparks.
                    add(Fx::sparkles(sparkles(mix(theme.accent, 0xffffff, 0.5), t0))
                        .on(node)
                        .seed(shot.id)
                        .at(t));
                    Fx::glow(GlowParams {
                        style: GlowStyle::Neon,
                        color: rgb(theme.accent),
                        core: rgb(0xffffff),
                        radius: 18.0,
                        intensity: 1.6,
                        heat: heat(age, 0.12, 0.9),
                        ..Default::default()
                    })
                    .on(node)
                }
            };
            add(layer.at(t));
        }
    }
    (kept, layers, pending)
}

/// Frozen noise, quantised into the theme. Bias keeps it mostly the dark stops,
/// with the accent only on the brightest peaks.
fn field_dither(theme: crate::theme::Theme) -> DitherParams {
    DitherParams {
        pattern: DitherPattern::Bayer8,
        input: FillInput::Noise,
        colors: Stops::hex(&[theme.surface, theme.bg, theme.border, theme.accent]),
        pixel: 3.0,
        scale: 48.0,
        speed: 0.0,
        bias: -0.32,
        contrast: 1.15,
        ..DitherParams::bayer()
    }
}
