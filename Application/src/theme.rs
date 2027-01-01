//! Zinc UI theme (2026-12-26): a faithful port of the Java `Theme.java`
//! palette (zinc backgrounds/borders/text for both light and dark) plus the
//! brand accents taken from the app icon – neon **orange** for the primary
//! action (the «Скачать» button and progress fills) and electric **cyan** for
//! secondary accents (hyperlinks and text selection).
//!
//! Functional status colours (success/danger/warning/info) stay green/red/etc.
//! so the elderly target user never confuses a signal: they differ per theme,
//! see [`palette`].

use eframe::egui::{self, Color32, Stroke};

/// Brand accent (icon "neon orange"): primary action button fill, progress
/// bar fills. Same on both themes; the label on top is [`ON_ACCENT`].
pub const ACCENT: Color32 = Color32::from_rgb(255, 122, 26);
/// Label colour on top of [`ACCENT`] (near-black: high contrast, readable).
pub const ON_ACCENT: Color32 = Color32::from_rgb(10, 10, 10);

/// Functional colours that differ per theme (zinc palette). Read the current
/// set with `palette(dark)`; `dark` comes from `ctx.visuals().dark_mode`.
#[derive(Clone, Copy)]
pub struct Palette {
    pub success: Color32,
    pub danger: Color32,
    pub warning: Color32,
    pub info: Color32,
    pub muted: Color32,
    /// Cyan hyperlink colour for the active theme.
    pub hyperlink: Color32,
    /// Download/history card surface (zinc `card`): filled cards on top of
    /// the page background.
    pub card: Color32,
    /// Card fill while the pointer is over the card – one step up from
    /// [`Self::card`] (matches the hover lift of the widget styles below).
    pub card_hover: Color32,
    /// 1 px border of cards and fields (zinc `border`).
    pub border: Color32,
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            success: Color32::from_rgb(34, 197, 94),    // #22C55E
            danger: Color32::from_rgb(248, 113, 113),   // #F87171
            warning: Color32::from_rgb(251, 191, 36),   // #FBBF24
            info: Color32::from_rgb(96, 165, 250),      // #60A5FA
            muted: Color32::from_rgb(161, 161, 170),    // #A1A1AA
            hyperlink: Color32::from_rgb(34, 211, 238), // cyan #22D3EE
            card: Color32::from_rgb(0x18, 0x18, 0x1B),
            card_hover: Color32::from_rgb(0x1F, 0x1F, 0x23),
            border: Color32::from_rgb(0x27, 0x27, 0x2A),
        }
    } else {
        Palette {
            success: Color32::from_rgb(22, 163, 74),   // #16A34A
            danger: Color32::from_rgb(220, 38, 38),    // #DC2626
            warning: Color32::from_rgb(217, 119, 6),   // #D97706
            info: Color32::from_rgb(37, 99, 235),      // #2563EB
            muted: Color32::from_rgb(113, 113, 122),   // #71717A
            hyperlink: Color32::from_rgb(8, 145, 178), // cyan-600 #0891B2
            card: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            card_hover: Color32::from_rgb(0xF4, 0xF4, 0xF5),
            border: Color32::from_rgb(0xE4, 0xE4, 0xE7),
        }
    }
}

/// Build the full [`egui::Visuals`] for the zinc theme. Backgrounds, cards,
/// borders and text come from `Theme.java`; selection/hyperlink carry the
/// cyan accent; the orange accent lives on the widgets themselves (buttons,
/// progress bars) via [`ACCENT`].
pub fn zinc_visuals(dark: bool) -> egui::Visuals {
    // Base on egui's own dark/light so unrelated fields (sliders, code, etc.)
    // keep sane values; we then override the palette-specific ones.
    let mut v = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.dark_mode = dark;

    let p = palette(dark);
    // Zinc surfaces (Theme.java light/dark) that are not carried by the
    // palette; card/card_hover/border come from `p` (single source of truth
    // shared with the download/history cards in `ui.rs`).
    let (bg, field_bg, progress_bg) = if dark {
        (
            Color32::from_rgb(0x09, 0x09, 0x0B), // bg
            Color32::from_rgb(0x0F, 0x0F, 0x12), // field bg
            Color32::from_rgb(0x27, 0x27, 0x2A), // progress trough
        )
    } else {
        (
            Color32::from_rgb(0xFA, 0xFA, 0xFA),
            Color32::from_rgb(0xFF, 0xFF, 0xFF),
            Color32::from_rgb(0xF4, 0xF4, 0xF5),
        )
    };
    let (card, card_hover, border) = (p.card, p.card_hover, p.border);

    v.window_fill = bg;
    v.panel_fill = bg;
    v.extreme_bg_color = field_bg; // TextEdit background
    v.text_edit_bg_color = Some(field_bg);
    v.faint_bg_color = progress_bg; // subtle backdrop (progress troughs, stripes)

    // Text: bright/regular primary + muted secondary. `override_text_color`
    // applies only to text without its own colour (see the old dark_visuals).
    let text = if dark {
        Color32::from_rgb(0xFA, 0xFA, 0xFA)
    } else {
        Color32::from_rgb(0x0A, 0x0A, 0x0A)
    };
    v.override_text_color = Some(text);
    v.weak_text_color = Some(p.muted);

    // Cyan secondary accent: hyperlinks + text selection.
    v.hyperlink_color = p.hyperlink;
    let (sel_bg, sel_stroke) = if dark {
        (
            Color32::from_rgba_unmultiplied(34, 211, 238, 70),
            Color32::from_rgb(165, 243, 252),
        )
    } else {
        (
            Color32::from_rgba_unmultiplied(34, 211, 238, 90),
            Color32::from_rgb(8, 145, 178),
        )
    };
    v.selection.bg_fill = sel_bg;
    v.selection.stroke = Stroke::new(1.0, sel_stroke);

    // Functional colours used by egui itself.
    v.warn_fg_color = p.warning;
    v.error_fg_color = p.danger;

    // Widgets: card fill, border stroke, text/icon colour. Hover/active lift
    // the card one step. `strong_text_color` (bold labels) reads
    // `widgets.active.fg_stroke.color`, so it must stay bright/readable.
    let border_stroke = Stroke::new(1.0, border);
    let fg = Stroke::new(1.0, text);
    v.widgets.noninteractive.bg_fill = card;
    v.widgets.noninteractive.weak_bg_fill = progress_bg;
    v.widgets.noninteractive.bg_stroke = border_stroke;
    v.widgets.noninteractive.fg_stroke = fg;
    v.widgets.inactive.bg_fill = card;
    v.widgets.inactive.weak_bg_fill = card;
    v.widgets.inactive.bg_stroke = border_stroke;
    v.widgets.inactive.fg_stroke = fg;
    v.widgets.hovered.bg_fill = card_hover;
    v.widgets.hovered.weak_bg_fill = card_hover;
    v.widgets.hovered.bg_stroke = border_stroke;
    v.widgets.hovered.fg_stroke = fg;
    v.widgets.active.bg_fill = card_hover;
    v.widgets.active.weak_bg_fill = card_hover;
    v.widgets.active.bg_stroke = border_stroke;
    v.widgets.active.fg_stroke = fg;
    v.widgets.open.bg_fill = card;
    v.widgets.open.weak_bg_fill = card;
    v.widgets.open.bg_stroke = border_stroke;
    v.widgets.open.fg_stroke = fg;

    // History table: the optional table view of the download list shares
    // the card surfaces
    // and zinc strokes – one palette source for both renderings. Stripes are
    // low-alpha lifts of the panel background (the documented recipe);
    // row/column lines are subtler than the border so the stripes carry the
    // scanning rhythm, not the lines. Cell margins stay generous: the target
    // user is elderly and rows must not feel cramped.
    let t = &mut v.table;
    t.striped = true;
    t.stripe_fill = Some(if dark {
        Color32::from_rgba_unmultiplied(255, 255, 255, 10)
    } else {
        Color32::from_rgba_unmultiplied(0, 0, 0, 8)
    });
    t.header_fill = card;
    t.hovered_row_fill = Some(card_hover);
    t.outer_stroke = border_stroke;
    t.corner_radius = egui::CornerRadius::same(8);
    t.header_stroke = border_stroke;
    t.row_stroke = Stroke::new(
        1.0,
        if dark {
            Color32::from_rgba_unmultiplied(255, 255, 255, 14)
        } else {
            Color32::from_rgba_unmultiplied(0, 0, 0, 12)
        },
    );
    t.column_stroke = t.row_stroke;
    t.cell_margin = egui::Margin::symmetric(8, 5);

    v
}

/// C4 (elderly target user, 2026-12-31): egui's default `Small` style is
/// 9 pt – too small for the hint lines (empty-state hint, «YouTube, Vimeo,
/// Twitter и др.») and the toast close button. Since egui 0.38 the text
/// styles live on `egui::Style` (NOT `Visuals` – `zinc_visuals` cannot
/// carry them), so this is applied once at startup via
/// `ctx.all_styles_mut`: `Style` persists across frames and theme
/// switches (`set_visuals` does not touch it). Only `Small` is bumped to
/// 12 pt; Body/Button/Heading/Monospace keep the egui defaults.
pub fn bump_small_text_style(style: &mut egui::Style) {
    style
        .text_styles
        .insert(egui::TextStyle::Small, egui::FontId::proportional(12.0));
}

/// Whether Windows currently uses the **light** app theme, via the registry
/// value `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize`
/// → `AppsUseLightTheme` (DWORD: 1 = light, 0 = dark). Returns `true` when
/// dark should be applied, i.e. it inverts the flag and defaults to dark if
/// the value is missing or the registry cannot be read (the safe default –
/// matches the icon's deep-black identity).
///
/// Uses raw advapi32 FFI (no extra crate), the same pattern as the rest of
/// the project (SystemParametersInfoW, FlashWindowEx).
pub fn windows_prefers_dark() -> bool {
    #[link(name = "Advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            hkey: *const std::ffi::c_void,
            sub_key: *const u16,
            name: *const u16,
            flags: u32,
            r#type: *mut u32,
            data: *mut u8,
            data_size: *mut u32,
        ) -> i32;
    }

    // HKEY handles are 32-bit values used as pointers (see winbase.h).
    const HKEY_CURRENT_USER: *const std::ffi::c_void = 0x8000_0002_i64 as *const std::ffi::c_void;
    const RRF_RT_REG_DWORD: u32 = 0x0000_0004;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let sub = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let name = wide("AppsUseLightTheme");
    let mut value: u32 = 1;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let mut vtype: u32 = 0;
    // SAFETY: pointers to stack locals; NUL-terminated wide strings; buffer
    // is a u32 of the advertised size. Return code checked below.
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            &mut vtype,
            &mut value as *mut u32 as *mut u8,
            &mut size,
        )
    };
    if ok != 0 {
        // Registry value absent / unreadable – keep the dark default.
        return true;
    }
    // AppsUseLightTheme: 1 = light, 0 = dark. Dark theme → return true.
    value != 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Colour as an [r, g, b, a] tuple – the palette pins are written in
    /// hex-friendly numeric form this way (no `to_srgb` in this egui).
    fn rgb(c: Color32) -> [u8; 4] {
        [c.r(), c.g(), c.b(), c.a()]
    }

    /// F5: the brand accent is icon orange #FF7A1A; a palette drift would
    /// silently repaint the primary «Скачать» button and progress fills.
    #[test]
    fn accent_is_brand_orange() {
        assert_eq!(ACCENT, Color32::from_rgb(255, 122, 26));
        assert_eq!(rgb(ACCENT), [255, 122, 26, 255]);
        // The label on top of the accent stays near-black (contrast).
        assert_eq!(rgb(ON_ACCENT), [10, 10, 10, 255]);
    }

    /// F5: dark palette pinned to the zinc/Theme.java values.
    #[test]
    fn palette_dark_is_pinned() {
        let p = palette(true);
        assert_eq!(rgb(p.success), [34, 197, 94, 255]); // #22C55E
        assert_eq!(rgb(p.danger), [248, 113, 113, 255]); // #F87171
        assert_eq!(rgb(p.warning), [251, 191, 36, 255]); // #FBBF24
        assert_eq!(rgb(p.info), [96, 165, 250, 255]); // #60A5FA
        assert_eq!(rgb(p.muted), [161, 161, 170, 255]); // #A1A1AA
        assert_eq!(rgb(p.hyperlink), [34, 211, 238, 255]); // cyan #22D3EE
        assert_eq!(rgb(p.card), [0x18, 0x18, 0x1B, 255]);
        assert_eq!(rgb(p.card_hover), [0x1F, 0x1F, 0x23, 255]);
        assert_eq!(rgb(p.border), [0x27, 0x27, 0x2A, 255]);
    }

    /// F5: light palette pinned to the zinc/Theme.java values.
    #[test]
    fn palette_light_is_pinned() {
        let p = palette(false);
        assert_eq!(rgb(p.success), [22, 163, 74, 255]); // #16A34A
        assert_eq!(rgb(p.danger), [220, 38, 38, 255]); // #DC2626
        assert_eq!(rgb(p.warning), [217, 119, 6, 255]); // #D97706
        assert_eq!(rgb(p.info), [37, 99, 235, 255]); // #2563EB
        assert_eq!(rgb(p.muted), [113, 113, 122, 255]); // #71717A
        assert_eq!(rgb(p.hyperlink), [8, 145, 178, 255]); // cyan-600
        assert_eq!(rgb(p.card), [0xFF, 0xFF, 0xFF, 255]);
        assert_eq!(rgb(p.card_hover), [0xF4, 0xF4, 0xF5, 255]);
        assert_eq!(rgb(p.border), [0xE4, 0xE4, 0xE7, 255]);
    }

    /// F5: zinc_visuals surfaces and accents derive from the same palette
    /// (single source of truth with the cards in ui.rs); dark_mode and the
    /// window fill follow the theme argument.
    #[test]
    fn zinc_visuals_surfaces_follow_palette() {
        for dark in [true, false] {
            let p = palette(dark);
            let v = zinc_visuals(dark);
            assert_eq!(v.dark_mode, dark);
            let bg = if dark {
                Color32::from_rgb(0x09, 0x09, 0x0B)
            } else {
                Color32::from_rgb(0xFA, 0xFA, 0xFA)
            };
            assert_eq!(v.window_fill, bg);
            assert_eq!(v.panel_fill, bg);
            assert_eq!(v.hyperlink_color, p.hyperlink);
            assert_eq!(v.warn_fg_color, p.warning);
            assert_eq!(v.error_fg_color, p.danger);
            assert_eq!(v.weak_text_color, Some(p.muted));
            assert_eq!(v.widgets.inactive.bg_fill, p.card);
            assert_eq!(v.widgets.hovered.bg_fill, p.card_hover);
            assert_eq!(v.table.header_fill, p.card);
            assert!(v.table.striped);
            assert_eq!(v.table.hovered_row_fill, Some(p.card_hover));
        }
    }
}
