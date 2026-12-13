//! Shared HSB conversion and VectorCraft-derived color harmony rules.
//!
//! Harmony definitions are adapted from VectorCraft; attribution is in
//! `docs/third-party-notices.md`. Keeping this logic here makes both egui and
//! Sable hosts use exactly the same palette math.

use crate::color::Rgba;

// ─────────────────────── 3. 色彩协调规则(复用 VectorCraft) ───────────────────────

// Adapted from VectorCraft's color-harmony rules; see docs/third-party-notices.md.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Harmony {
    Complementary,
    Complementary2,
    SplitComplementary,
    LeftComplement,
    RightComplement,
    Analogous,
    Analogous2,
    Monochromatic,
    Shades,
    Triad,
    Triad2,
    Triad3,
    Tetrad,
    Tetrad2,
    Tetrad3,
    Compound,
    Compound2,
    HighContrast,
    HighContrast2,
    HighContrast3,
    Pentagram,
}

#[derive(Clone, Copy)]
struct HarmonyTone {
    turn: f64,
    saturation: f64,
    brightness: HarmonyBrightness,
}
#[derive(Clone, Copy)]
enum HarmonyBrightness {
    Times(f64),
    Contrast,
}
const fn harmony_sv(turn: f64, saturation: f64, brightness: f64) -> HarmonyTone {
    HarmonyTone {
        turn,
        saturation,
        brightness: HarmonyBrightness::Times(brightness),
    }
}
const fn harmony_t(turn: f64) -> HarmonyTone {
    harmony_sv(turn, 1.0, 1.0)
}
const fn harmony_soft(turn: f64) -> HarmonyTone {
    harmony_sv(turn, 0.5, 1.0)
}
const fn harmony_deep(turn: f64) -> HarmonyTone {
    harmony_sv(turn, 1.0, 0.6)
}
const fn harmony_contrast(turn: f64) -> HarmonyTone {
    HarmonyTone {
        turn,
        saturation: 1.0,
        brightness: HarmonyBrightness::Contrast,
    }
}
fn contrast_brightness(value: f64) -> f64 {
    if value >= 0.5 {
        value * 0.3
    } else {
        0.7 + 0.3 * value
    }
}

impl Harmony {
    pub const ALL: [Harmony; 21] = [
        Self::Complementary,
        Self::Complementary2,
        Self::SplitComplementary,
        Self::LeftComplement,
        Self::RightComplement,
        Self::Analogous,
        Self::Analogous2,
        Self::Monochromatic,
        Self::Shades,
        Self::Triad,
        Self::Triad2,
        Self::Triad3,
        Self::Tetrad,
        Self::Tetrad2,
        Self::Tetrad3,
        Self::Compound,
        Self::Compound2,
        Self::HighContrast,
        Self::HighContrast2,
        Self::HighContrast3,
        Self::Pentagram,
    ];
    pub fn key(self) -> &'static str {
        match self {
            Self::Complementary => "ui-app-color-harmony-complementary",
            Self::Complementary2 => "ui-app-color-harmony-complementary-2",
            Self::SplitComplementary => "ui-app-color-harmony-split-complementary",
            Self::LeftComplement => "ui-app-color-harmony-left-complement",
            Self::RightComplement => "ui-app-color-harmony-right-complement",
            Self::Analogous => "ui-app-color-harmony-analogous",
            Self::Analogous2 => "ui-app-color-harmony-analogous-2",
            Self::Monochromatic => "ui-app-color-harmony-monochromatic",
            Self::Shades => "ui-app-color-harmony-shades",
            Self::Triad => "ui-app-color-harmony-triad",
            Self::Triad2 => "ui-app-color-harmony-triad-2",
            Self::Triad3 => "ui-app-color-harmony-triad-3",
            Self::Tetrad => "ui-app-color-harmony-tetrad",
            Self::Tetrad2 => "ui-app-color-harmony-tetrad-2",
            Self::Tetrad3 => "ui-app-color-harmony-tetrad-3",
            Self::Compound => "ui-app-color-harmony-compound",
            Self::Compound2 => "ui-app-color-harmony-compound-2",
            Self::HighContrast => "ui-app-color-harmony-high-contrast",
            Self::HighContrast2 => "ui-app-color-harmony-high-contrast-2",
            Self::HighContrast3 => "ui-app-color-harmony-high-contrast-3",
            Self::Pentagram => "ui-app-color-harmony-pentagram",
        }
    }
    fn tones(self) -> &'static [HarmonyTone] {
        match self {
            Self::Complementary => const { &[harmony_t(0.0), harmony_t(180.0)] },
            Self::Complementary2 => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_soft(0.0),
                        harmony_t(180.0),
                        harmony_soft(180.0),
                    ]
                }
            }
            Self::SplitComplementary => {
                const { &[harmony_t(0.0), harmony_t(150.0), harmony_t(210.0)] }
            }
            Self::LeftComplement => const { &[harmony_t(0.0), harmony_t(-30.0), harmony_t(150.0)] },
            Self::RightComplement => const { &[harmony_t(0.0), harmony_t(30.0), harmony_t(210.0)] },
            Self::Analogous => const { &[harmony_t(0.0), harmony_t(30.0), harmony_t(-30.0)] },
            Self::Analogous2 => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_t(30.0),
                        harmony_t(60.0),
                        harmony_t(-30.0),
                        harmony_t(-60.0),
                    ]
                }
            }
            Self::Monochromatic => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_sv(0.0, 0.5, 1.0),
                        harmony_sv(0.0, 1.0, 0.6),
                        harmony_sv(0.0, 0.25, 1.0),
                        harmony_sv(0.0, 1.0, 0.35),
                    ]
                }
            }
            Self::Shades => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_sv(0.0, 1.0, 0.8),
                        harmony_sv(0.0, 1.0, 0.6),
                        harmony_sv(0.0, 1.0, 0.4),
                        harmony_sv(0.0, 1.0, 0.2),
                    ]
                }
            }
            Self::Triad => const { &[harmony_t(0.0), harmony_t(120.0), harmony_t(240.0)] },
            Self::Triad2 => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_t(120.0),
                        harmony_soft(120.0),
                        harmony_t(240.0),
                        harmony_soft(240.0),
                    ]
                }
            }
            Self::Triad3 => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_t(120.0),
                        harmony_deep(120.0),
                        harmony_t(240.0),
                        harmony_deep(240.0),
                    ]
                }
            }
            Self::Tetrad => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_t(60.0),
                        harmony_t(180.0),
                        harmony_t(240.0),
                    ]
                }
            }
            Self::Tetrad2 => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_t(90.0),
                        harmony_t(180.0),
                        harmony_t(270.0),
                    ]
                }
            }
            Self::Tetrad3 => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_t(30.0),
                        harmony_t(180.0),
                        harmony_t(210.0),
                    ]
                }
            }
            Self::Compound => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_t(40.0),
                        harmony_t(160.0),
                        harmony_t(200.0),
                    ]
                }
            }
            Self::Compound2 => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_t(-40.0),
                        harmony_t(160.0),
                        harmony_t(200.0),
                    ]
                }
            }
            Self::HighContrast => const { &[harmony_t(0.0), harmony_contrast(180.0)] },
            Self::HighContrast2 => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_contrast(0.0),
                        harmony_t(180.0),
                        harmony_contrast(180.0),
                    ]
                }
            }
            Self::HighContrast3 => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_contrast(120.0),
                        harmony_contrast(240.0),
                    ]
                }
            }
            Self::Pentagram => {
                const {
                    &[
                        harmony_t(0.0),
                        harmony_t(72.0),
                        harmony_t(144.0),
                        harmony_t(216.0),
                        harmony_t(288.0),
                    ]
                }
            }
        }
    }
    pub fn apply(self, base: Rgba) -> Vec<Rgba> {
        let (hue, saturation, value) = rgb_to_hsb(base.r, base.g, base.b);
        std::iter::once(base)
            .chain(self.tones()[1..].iter().map(|tone| {
                let brightness = match tone.brightness {
                    HarmonyBrightness::Times(factor) => value * factor,
                    HarmonyBrightness::Contrast => contrast_brightness(value),
                };
                let (r, g, b) = hsb_to_rgb(
                    hue + tone.turn,
                    (saturation * tone.saturation).clamp(0.0, 1.0),
                    brightness.clamp(0.0, 1.0),
                );
                Rgba::new(r, g, b, base.a)
            }))
            .collect()
    }
}

/// RGB(0..255)→ HSB(`h 0..360`, `s/v 0..1`)。
pub fn rgb_to_hsb(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let (rf, gf, bf) = (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let d = max - min;
    let h = if d.abs() < f64::EPSILON {
        0.0
    } else if (max - rf).abs() < f64::EPSILON {
        60.0 * (((gf - bf) / d) % 6.0)
    } else if (max - gf).abs() < f64::EPSILON {
        60.0 * ((bf - rf) / d + 2.0)
    } else {
        60.0 * ((rf - gf) / d + 4.0)
    };
    let s = if max.abs() < f64::EPSILON {
        0.0
    } else {
        d / max
    };
    (h.rem_euclid(360.0), s, max)
}

/// HSB → RGB(0..255)。
pub fn hsb_to_rgb(h: f64, s: f64, v: f64) -> (u8, u8, u8) {
    let h = h.rem_euclid(360.0);
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = match h as u32 / 60 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let q = |x: f64| ((x + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    (q(r1), q(g1), q(b1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rule_keeps_the_base_first_and_preserves_alpha() {
        let base = Rgba::new(57, 125, 208, 96);
        assert_eq!(Harmony::ALL.len(), 21);
        for rule in Harmony::ALL {
            let colors = rule.apply(base);
            assert_eq!(colors.first(), Some(&base));
            assert!(colors.iter().all(|color| color.a == base.a));
        }
    }

    #[test]
    fn complementary_rule_turns_red_to_cyan() {
        let colors = Harmony::Complementary.apply(Rgba::new(255, 0, 0, 96));
        assert_eq!(
            colors,
            vec![Rgba::new(255, 0, 0, 96), Rgba::new(0, 255, 255, 96)]
        );
    }
}
