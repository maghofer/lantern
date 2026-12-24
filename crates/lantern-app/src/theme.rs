//! Lantern's colour system on top of egui's dark theme.
//!
//! Designed for dim-room film-archive QC on calibrated monitors:
//! - Surfaces, borders and text stay strictly achromatic (neutral grey) so the surround never
//!   biases white balance or colour judgement of the picture.
//! - Active / selected controls keep a quiet charcoal fill and signal state with the icon's gold,
//!   so the eye finds them without glowing blocks distracting from the frame.
//! - Semantic and domain colours (warnings, errors, cache tiers, A/B compare, scopes) are muted
//!   to avoid glare over multi-hour sessions and live here as one shared palette.

use egui::{Color32, Context, FontFamily, FontId, Stroke, TextStyle, Theme};

// --- Neutral grey ramp (strictly achromatic, darkest to lightest) ----------------------------

/// Background of scope canvases (histogram, waveform, vectorscope).
pub const CANVAS_SCOPE: Color32 = Color32::from_gray(12);
/// Recessed wells: text-edit fields, scrollbar tracks.
pub const SURFACE_WELL: Color32 = Color32::from_gray(16);
/// Neutral surround around the picture in the main viewer.
pub const VIEWER_BG: Color32 = Color32::from_gray(18);
/// Track surfaces: timeline bar, standalone audio waveform lanes.
pub const SURFACE_TRACK: Color32 = Color32::from_gray(22);
/// Docked panels: top bar, bottom bar, side panels.
pub const PANEL_BG: Color32 = Color32::from_gray(26);
/// Elevated surfaces: floating windows, dialogs, menus and popups.
pub const WINDOW_BG: Color32 = Color32::from_gray(30);
/// Idle interactive button fill.
const WIDGET_BG: Color32 = Color32::from_gray(40);
/// Interactive widget fill that must always read (checkboxes, radio buttons, slider rails).
const WIDGET_BG_STRONG: Color32 = Color32::from_gray(48);
/// Hovered interactive widget fill.
const WIDGET_HOVER_BG: Color32 = Color32::from_gray(54);
/// Pressed / active interactive widget fill.
const WIDGET_ACTIVE_BG: Color32 = Color32::from_gray(36);
/// Subtle hairlines: panel separators, scope/canvas frames, list headers, track dividers.
pub const BORDER_SUBTLE: Color32 = Color32::from_gray(44);
/// Stronger structural borders: floating windows, timeline frame, parade dividers, zero-dB axis.
pub const BORDER_STRONG: Color32 = Color32::from_gray(62);
/// Hovered interactive widget outline.
const BORDER_HOVER: Color32 = Color32::from_gray(110);

// --- Text hierarchy (dim-room readable without halation) -------------------------------------

/// Lowest-priority captions, keyboard hints, waveform ruler ticks.
pub const TEXT_MUTED: Color32 = Color32::from_gray(118);
/// Secondary labels, metadata keys, file sizes, scope graticules (`Visuals::weak_text_color`).
pub const TEXT_WEAK: Color32 = Color32::from_gray(142);
/// Intermediate neutral for loading notes and waveform ruler/peak readouts.
pub const TEXT_SUBTLE: Color32 = Color32::from_gray(165);
/// Primary body and button text.
pub const TEXT_BODY: Color32 = Color32::from_gray(194);
/// Emphasized text, current frame number, hovered buttons and viewer readout pills.
pub const TEXT_STRONG: Color32 = Color32::from_gray(232);

// --- Overlays & pills over the picture / scopes ----------------------------------------------

/// Dark translucent backing pill behind floating viewer and scope readouts.
pub const OVERLAY_BG: Color32 = Color32::from_black_alpha(196);
/// Subtle 1 px border around floating overlay pills.
pub const OVERLAY_BORDER: Color32 = Color32::from_gray(56);
/// Darkening mask outside the marquee or outside the in/out range.
pub const OVERLAY_SHADE: Color32 = Color32::from_black_alpha(128);
/// Dark halo under bright lines drawn over arbitrary picture pixels (marquee).
pub const OVERLAY_STROKE_SHADOW: Color32 = Color32::from_black_alpha(168);
/// Subtle graticule lines inside scopes.
pub const GRID_LINE: Color32 = Color32::from_rgba_premultiplied(28, 28, 28, 28);
/// Pointer hover crosshair / scrub hairline.
pub const HAIRLINE: Color32 = Color32::from_rgba_premultiplied(68, 68, 68, 68);
/// Vectorscope skin-tone ("I") reference line.
pub const SCOPE_SKIN_LINE: Color32 = Color32::from_rgba_premultiplied(99, 73, 52, 110); // (230, 170, 120) at alpha 110

// --- Gold accent (from the icon) -------------------------------------------------------------

/// Selected controls, text cursor, marquee frame, in/out brackets, Cineon guides, wave playhead.
pub const ACCENT_GOLD: Color32 = Color32::from_rgb(224, 174, 76);
/// Active setting labels on dark chrome (LUT, View, Audio, Exposure), hyperlinks, marquee readout.
pub const ACCENT_TEXT: Color32 = Color32::from_rgb(242, 204, 114);
/// Fill of a selected control: warm charcoal just above `PANEL_BG`.
const SELECTED_FILL: Color32 = Color32::from_rgb(42, 36, 26);
/// Selected rows of a list (the playlist): brighter than a selected button.
pub const ROW_SELECTED: Color32 = Color32::from_rgb(74, 60, 34);

// --- Semantic colours ------------------------------------------------------------------------

/// Warnings and non-fatal alerts: warmer amber, distinct from active gold.
pub const WARN_TEXT: Color32 = Color32::from_rgb(232, 166, 62);
/// Readable error text on dark panels.
pub const ERROR_TEXT: Color32 = Color32::from_rgb(228, 104, 96);
/// Solid signal red for missing-frame bars, audio clipping, MISSING FRAME covers and LIVE badges.
pub const STATUS_ALERT: Color32 = Color32::from_rgb(218, 72, 62);
/// Frames that are there but cannot be read (timeline, cover): apart from the missing ones' red.
pub const UNREADABLE: Color32 = Color32::from_rgb(214, 96, 178);
/// Confirmations, clean check summaries, copied notes.
pub const OK_TEXT: Color32 = Color32::from_rgb(132, 196, 142);

// --- Domain colours (timeline cache, A/B compare, channels, audio, browser icons) ------------

/// Timeline: frames cached in RAM.
pub const CACHE_RAM: Color32 = Color32::from_rgb(76, 168, 96);
/// Timeline: frames cached on local SSD.
pub const CACHE_SSD: Color32 = Color32::from_rgb(82, 142, 226);
/// Compare side A, pixel-probe box, video 16/235 guide lines.
pub const COMPARE_A: Color32 = Color32::from_rgb(118, 192, 240);
/// Compare side B (top bar, wipe handle, side label, timeline RAM track, bottom-bar frame).
pub const COMPARE_B: Color32 = Color32::from_rgb(235, 150, 72);
/// B's handle on the timeline under the pointer.
pub const COMPARE_B_HOT: Color32 = Color32::from_rgb(255, 186, 118);
/// Compare side B frame extent on the timeline.
pub const COMPARE_B_DIM: Color32 = Color32::from_rgb(92, 60, 32);
/// Standalone audio waveform trace.
pub const WAVE_TRACE: Color32 = Color32::from_rgb(98, 180, 230);
/// Channel-view buttons (R / G / B) at matched perceptual brightness.
pub const CHANNEL_R: Color32 = Color32::from_rgb(224, 102, 98);
pub const CHANNEL_G: Color32 = Color32::from_rgb(104, 198, 114);
pub const CHANNEL_B: Color32 = Color32::from_rgb(114, 158, 236);
/// File-browser painted row icons.
pub const ICON_FOLDER: Color32 = Color32::from_rgb(212, 174, 92);
pub const ICON_SEQUENCE: Color32 = Color32::from_rgb(116, 168, 232);
pub const ICON_MOVIE: Color32 = Color32::from_rgb(136, 194, 138);
pub const ICON_SOUND: Color32 = Color32::from_rgb(118, 184, 222);
pub const ICON_DISC: Color32 = Color32::from_rgb(184, 176, 160);

/// Lifts dark marker swatch colours (e.g. Resolve's Cocoa, Purple or Blue) just enough to stay
/// readable as text on `PANEL_BG` while preserving their hue.
pub fn readable_swatch([r, g, b]: [u8; 3]) -> Color32 {
    let luma = 0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32;
    if luma >= 125.0 {
        return Color32::from_rgb(r, g, b);
    }
    let lift = ((125.0 - luma) / (220.0 - luma)).clamp(0.0, 0.55);
    let mix = |c: u8| (c as f32 + (220.0 - c as f32) * lift).round() as u8;
    Color32::from_rgb(mix(r), mix(g), mix(b))
}

/// A strong label for a tab-like selectable: `.strong()` alone would draw it in the bright
/// strong-text colour even when selected, hiding the gold.
pub fn tab_text(ui: &egui::Ui, selected: bool, text: impl Into<String>) -> egui::RichText {
    let t = egui::RichText::new(text).strong();
    if selected { t.color(ui.visuals().selection.stroke.color) } else { t }
}

/// egui's fonts, with Hack (the monospace font) as a fallback for proportional text: Ubuntu
/// Light has no arrows or triangles (→ ▶ ◀), Hack has. egui's emoji fonts are left out (since
/// 0.37 behind `monochrome_emoji_fonts`): a test checks every character in the code against these.
pub fn fonts() -> egui::FontDefinitions {
    let mut f = egui::FontDefinitions::default();
    if let Some(prop) = f.families.get_mut(&FontFamily::Proportional) {
        let at = prop.iter().position(|n| n == "Ubuntu-Light").map_or(0, |i| i + 1);
        prop.insert(at, "Hack".to_owned());
    }
    f
}

pub fn apply(ctx: &Context) {
    ctx.set_fonts(fonts());
    ctx.style_mut_of(Theme::Dark, |s| {
        // egui defaults Small to 9 pt, which is barely readable at 4K / 100% scaling.
        s.text_styles.insert(TextStyle::Small, FontId::new(11.5, FontFamily::Proportional));
        let v = &mut s.visuals;

        // Neutral grey surfaces & borders.
        v.panel_fill = PANEL_BG;
        v.window_fill = WINDOW_BG;
        v.window_stroke = Stroke::new(1.0, BORDER_STRONG);
        v.extreme_bg_color = SURFACE_WELL;
        v.faint_bg_color = Color32::from_additive_luminance(4);
        v.code_bg_color = WIDGET_BG;

        // Widget states along the same neutral ramp.
        v.widgets.noninteractive.bg_fill = PANEL_BG;
        v.widgets.noninteractive.weak_bg_fill = PANEL_BG;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_BODY);

        v.widgets.inactive.weak_bg_fill = WIDGET_BG;
        v.widgets.inactive.bg_fill = WIDGET_BG_STRONG;
        v.widgets.inactive.bg_stroke = Stroke::NONE;
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_BODY);

        v.widgets.hovered.weak_bg_fill = WIDGET_HOVER_BG;
        v.widgets.hovered.bg_fill = BORDER_STRONG;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HOVER);
        v.widgets.hovered.fg_stroke = Stroke::new(1.5, TEXT_STRONG);

        v.widgets.active.weak_bg_fill = WIDGET_ACTIVE_BG;
        v.widgets.active.bg_fill = WIDGET_HOVER_BG;
        v.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_GOLD);
        v.widgets.active.fg_stroke = Stroke::new(2.0, TEXT_STRONG);

        v.widgets.open.weak_bg_fill = WIDGET_BG_STRONG;
        v.widgets.open.bg_fill = WINDOW_BG;
        v.widgets.open.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
        v.widgets.open.fg_stroke = Stroke::new(1.0, TEXT_STRONG);

        // Selection, accent, text hierarchy and semantic defaults.
        v.selection.bg_fill = SELECTED_FILL;
        v.selection.stroke = Stroke::new(1.0, ACCENT_GOLD);
        v.hyperlink_color = ACCENT_TEXT;
        v.weak_text_color = Some(TEXT_WEAK);
        v.disabled_alpha = 0.55;
        v.warn_fg_color = WARN_TEXT;
        v.error_fg_color = ERROR_TEXT;
        v.text_cursor.stroke = Stroke::new(1.5, ACCENT_GOLD);
        v.ime_composition.active_underline_stroke = Stroke::new(2.0, ACCENT_GOLD);
        v.ime_composition.inactive_underline_stroke = Stroke::new(2.0, ACCENT_GOLD.linear_multiply(0.5));
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use egui::{FontFamily, FontId};

    /// Every character in the workspace's code (comments aside) has a glyph in the fonts Lantern
    /// ships, so no UI text shows a missing-glyph box. Draw the symbol (see `open_browser`'s icons)
    /// or pick another character when this fails.
    #[test]
    fn every_character_in_the_code_has_a_glyph() {
        let ctx = egui::Context::default();
        ctx.set_fonts(super::fonts());
        // The font atlas upload has no renderer here; epaint panics on dropping it unapplied.
        ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut missing: BTreeMap<char, Vec<String>> = BTreeMap::new();
        let mut files = vec![crates.to_path_buf()];
        while let Some(p) = files.pop() {
            if p.is_dir() {
                files.extend(std::fs::read_dir(&p).unwrap().flatten().map(|e| e.path()).filter(|p| !p.ends_with("target")));
                continue;
            }
            if p.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            // Tests come last in a file and may hold any text as data.
            for (n, line) in text.lines().take_while(|l| !l.starts_with("#[cfg(test)]")).enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                let code = line.find(" // ").map_or(line, |i| &line[..i]);
                for c in code.chars().filter(|c| !c.is_ascii()) {
                    let lacking: Vec<&str> = [(FontFamily::Proportional, "proportional"), (FontFamily::Monospace, "monospace")]
                        .into_iter()
                        .filter(|(fam, _)| !ctx.fonts_mut(|f| f.has_glyph(&FontId::new(12.0, fam.clone()), c)))
                        .map(|(_, name)| name)
                        .collect();
                    if !lacking.is_empty() {
                        let at = format!("{}:{} ({})", p.strip_prefix(crates).unwrap().display(), n + 1, lacking.join(", "));
                        missing.entry(c).or_default().push(at);
                    }
                }
            }
        }
        let report: Vec<String> = missing.iter().map(|(c, at)| format!("'{c}' (U+{:04X}) at {}", *c as u32, at.join(", "))).collect();
        assert!(report.is_empty(), "characters without a glyph:\n{}", report.join("\n"));
    }
}
