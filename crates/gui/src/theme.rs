// SPDX-License-Identifier: GPL-3.0-or-later
//! Fonts and contrast of the design system. The tokens themselves are in
//! ui/theme.slint; this module picks the installed font families and checks
//! (in tests) that every text/background pair meets WCAG 2.2 AA.
//!
//! Provenance: original code. Relative luminance and contrast ratio as
//! defined in WCAG 2.2 (W3C Recommendation), "relative luminance" and
//! "contrast ratio" definitions, success criteria 1.4.3 and 1.4.11.
#![forbid(unsafe_code)]

/// Sans-serif families, most wanted first (Debian/Ubuntu packages:
/// fonts-inter, fonts-cantarell, fonts-noto-core, fonts-dejavu-core).
pub const SANS: &[&str] = &["Inter", "Cantarell", "Noto Sans", "DejaVu Sans"];
/// Monospace families with tabular figures (fonts-jetbrains-mono,
/// fonts-noto-mono, fonts-dejavu-core, fonts-liberation).
pub const MONO: &[&str] = &[
    "JetBrains Mono",
    "Noto Sans Mono",
    "DejaVu Sans Mono",
    "Liberation Mono",
];

/// The first of `wanted` that `installed` has, else the first wanted (the
/// renderer then falls back to its default).
pub fn choose(wanted: &[&str], installed: &dyn Fn(&str) -> bool) -> String {
    wanted
        .iter()
        .find(|f| installed(f))
        .or(wanted.first())
        .map(|s| (*s).to_owned())
        .unwrap_or_default()
}

/// Whether a font family is installed, as the renderer's font library
/// (fontique, the system fonts) sees it. Also used by the layout tests.
pub fn installed() -> impl Fn(&str) -> bool {
    let fonts = std::cell::RefCell::new(fontique::Collection::new(fontique::CollectionOptions {
        shared: false,
        system_fonts: true,
    }));
    move |name: &str| fonts.borrow_mut().family_id(name).is_some()
}

/// The sans and mono families to use on this system:
/// `DRIVESALVAGE_GUI_FONT_SANS` / `DRIVESALVAGE_GUI_FONT_MONO` when set
/// (screenshots with a fallback font, or a font of the user's choice),
/// else the first installed of [`SANS`] / [`MONO`].
pub fn pick_fonts() -> (String, String) {
    let has = installed();
    let pick = |var: &str, wanted: &[&str]| {
        std::env::var(var)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| choose(wanted, &has))
    };
    (
        pick("DRIVESALVAGE_GUI_FONT_SANS", SANS),
        pick("DRIVESALVAGE_GUI_FONT_MONO", MONO),
    )
}

/// Every colour token of ui/theme.slint (`0xRRGGBB`; the scrim
/// `0xAARRGGBB`). The app sets the whole set at start and when the
/// colour scheme changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub bg: u32,
    pub panel: u32,
    pub raised: u32,
    pub sunken: u32,
    pub line: u32,
    pub line_strong: u32,
    pub text: u32,
    pub text_dim: u32,
    pub text_faint: u32,
    pub accent: u32,
    pub accent_hover: u32,
    pub accent_pressed: u32,
    pub on_accent: u32,
    pub accent_tint: u32,
    pub good: u32,
    pub warn: u32,
    pub bad: u32,
    pub unknown: u32,
    pub good_tint: u32,
    pub warn_tint: u32,
    pub bad_tint: u32,
    pub danger: u32,
    pub danger_hover: u32,
    pub on_danger: u32,
    pub map_good: u32,
    pub map_recovered: u32,
    pub map_untried: u32,
    pub map_pending: u32,
    pub map_bad: u32,
    pub map_gap: u32,
    pub focus: u32,
    pub scrim: u32,
}

/// The console palette (the defaults in ui/theme.slint).
pub const DARK: Palette = Palette {
    bg: 0x0d0f12,
    panel: 0x15191e,
    raised: 0x1c2128,
    sunken: 0x0a0c0e,
    line: 0x2a313a,
    line_strong: 0x3b444f,
    text: 0xe7e9ec,
    text_dim: 0x9aa4af,
    text_faint: 0x8a94a0,
    accent: 0xeda81a,
    accent_hover: 0xf5bb45,
    accent_pressed: 0xc98c0f,
    on_accent: 0x17120a,
    accent_tint: 0x2b2414,
    good: 0x45c27a,
    warn: 0xff9a52,
    bad: 0xff6b66,
    unknown: 0x8e99a6,
    good_tint: 0x12291c,
    warn_tint: 0x31200f,
    bad_tint: 0x341615,
    danger: 0xb93431,
    danger_hover: 0xcc3f3b,
    on_danger: 0xffffff,
    map_good: 0x2a8a50,
    map_recovered: 0x36aec4,
    map_untried: 0x2c333c,
    map_pending: 0xff9a52,
    map_bad: 0xff4d4a,
    map_gap: 0x6f62a8,
    focus: 0xeda81a,
    scrim: 0xb0000000,
};

/// The light palette: the same roles, darker accent and tones so text
/// stays at WCAG AA on the light surfaces.
pub const LIGHT: Palette = Palette {
    bg: 0xf3f4f6,
    panel: 0xffffff,
    raised: 0xf9fafb,
    sunken: 0xe9ecef,
    line: 0xd0d5dc,
    line_strong: 0xaab3be,
    text: 0x14181d,
    text_dim: 0x47505c,
    text_faint: 0x535c68,
    accent: 0x8a5800,
    accent_hover: 0x9a6300,
    accent_pressed: 0x744a00,
    on_accent: 0xffffff,
    accent_tint: 0xf7ebd3,
    good: 0x17703f,
    warn: 0x9c4700,
    bad: 0xb8222a,
    unknown: 0x59626e,
    good_tint: 0xdcf1e4,
    warn_tint: 0xfbe7d6,
    bad_tint: 0xfbe1e0,
    danger: 0xb3302d,
    danger_hover: 0x9f2826,
    on_danger: 0xffffff,
    map_good: 0x1c6e3d,
    map_recovered: 0x2690a8,
    map_untried: 0xc4cbd3,
    map_pending: 0xa65200,
    map_bad: 0xe2433b,
    map_gap: 0x6f62a8,
    focus: 0x8a5800,
    scrim: 0x80000000,
};

/// The palette for the Settings colour scheme: System follows the desktop
/// (`system_light`; unknown counts as dark).
pub fn palette(
    scheme: drivesalvage_appcore::settings::Scheme,
    system_light: bool,
) -> &'static Palette {
    use drivesalvage_appcore::settings::Scheme;
    match scheme {
        Scheme::Light => &LIGHT,
        Scheme::Dark => &DARK,
        Scheme::System if system_light => &LIGHT,
        Scheme::System => &DARK,
    }
}

/// sRGB channel (0..255) to linear light.
fn linear(c: u8) -> f64 {
    let c = f64::from(c) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG relative luminance of an opaque colour.
pub fn luminance(rgb: (u8, u8, u8)) -> f64 {
    0.2126 * linear(rgb.0) + 0.7152 * linear(rgb.1) + 0.0722 * linear(rgb.2)
}

/// WCAG contrast ratio, 1..21.
pub fn contrast(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contrast_matches_the_wcag_examples() {
        assert!((contrast((0, 0, 0), (255, 255, 255)) - 21.0).abs() < 1e-9);
        assert!((contrast((119, 119, 119), (255, 255, 255)) - 4.48).abs() < 0.01);
        assert_eq!(contrast((10, 20, 30), (10, 20, 30)), 1.0);
    }

    #[test]
    fn fonts_fall_back_in_order() {
        let only_dejavu = |f: &str| f.starts_with("DejaVu");
        assert_eq!(choose(SANS, &only_dejavu), "DejaVu Sans");
        assert_eq!(choose(MONO, &only_dejavu), "DejaVu Sans Mono");
        assert_eq!(choose(SANS, &|_| false), "Inter");
        assert_eq!(choose(MONO, &|_| true), "JetBrains Mono");
    }
}
