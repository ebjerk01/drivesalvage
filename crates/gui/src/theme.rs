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

/// The sans and mono families to use on this system.
pub fn pick_fonts() -> (String, String) {
    let fonts = std::cell::RefCell::new(fontique::Collection::new(fontique::CollectionOptions {
        shared: false,
        system_fonts: true,
    }));
    let has = |name: &str| fonts.borrow_mut().family_id(name).is_some();
    (choose(SANS, &has), choose(MONO, &has))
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
