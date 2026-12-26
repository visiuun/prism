//! Pure-black OLED theme: colours, fonts and egui style.

use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily, FontId, Stroke};
use std::sync::Arc;

pub const BG: Color32 = Color32::from_rgb(0x00, 0x00, 0x00);
pub const SURFACE: Color32 = Color32::from_rgb(0x0a, 0x0a, 0x0b);
pub const RAISED: Color32 = Color32::from_rgb(0x11, 0x11, 0x13);
pub const FIELD: Color32 = Color32::from_rgb(0x15, 0x15, 0x18);
pub const BORDER: Color32 = Color32::from_rgb(0x1c, 0x1c, 0x20);
pub const BORDER_HI: Color32 = Color32::from_rgb(0x2b, 0x2b, 0x31);
pub const TEXT: Color32 = Color32::from_rgb(0xf5, 0xf5, 0xf7);
pub const TEXT_2: Color32 = Color32::from_rgb(0xa1, 0xa1, 0xaa);
pub const TEXT_3: Color32 = Color32::from_rgb(0x62, 0x62, 0x6b);
pub const ACCENT: Color32 = Color32::from_rgb(0xff, 0x3b, 0x30);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0xff, 0x5d, 0x53);
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(0x20, 0x0b, 0x09);
pub const GREEN: Color32 = Color32::from_rgb(0x32, 0xd7, 0x4b);
pub const AMBER: Color32 = Color32::from_rgb(0xff, 0xcc, 0x00);
pub const RED: Color32 = Color32::from_rgb(0xff, 0x6b, 0x6b);
pub const BLUE: Color32 = Color32::from_rgb(0x64, 0xd2, 0xff);
pub const BLUE_SOFT: Color32 = Color32::from_rgb(0x0a, 0x1a, 0x21);
pub const DANGER_HOVER: Color32 = Color32::from_rgb(0x2a, 0x14, 0x14);

pub const R_CARD: u8 = 16;
pub const R_CTRL: u8 = 10;

pub fn bold() -> FontFamily {
    FontFamily::Name("bold".into())
}

pub fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn f(size: f32) -> FontId {
    FontId::proportional(size)
}

pub fn fb(size: f32) -> FontId {
    FontId::new(size, bold())
}

pub fn mono(size: f32) -> FontId {
    FontId::monospace(size)
}

pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let dir = if cfg!(windows) {
        std::path::PathBuf::from(std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into())).join("Fonts")
    } else {
        std::path::PathBuf::from("/usr/share/fonts")
    };
    let mut load = |key: &str, files: &[&str]| -> bool {
        for name in files {
            if let Ok(bytes) = std::fs::read(dir.join(name)) {
                fonts.font_data.insert(key.to_string(), Arc::new(FontData::from_owned(bytes)));
                return true;
            }
        }
        false
    };
    let ui = load("ui", &["segoeui.ttf"]);
    let semi = load("ui-semibold", &["seguisb.ttf", "segoeuib.ttf"]);
    let bold_font = load("ui-bold", &["segoeuib.ttf", "seguisb.ttf"]);
    let mono_font = load("mono", &["CascadiaMono.ttf", "consola.ttf"]);
    let symbols = load("symbols", &["seguisym.ttf"]);
    let prop = fonts.families.entry(FontFamily::Proportional).or_default();
    if ui {
        prop.insert(0, "ui".into());
    }
    if symbols {
        prop.push("symbols".into());
    }
    let base: Vec<String> = fonts.families[&FontFamily::Proportional].clone();
    let mut semi_list: Vec<String> = if semi { vec!["ui-semibold".into()] } else { vec![] };
    semi_list.extend(base.iter().cloned());
    fonts.families.insert(semibold(), semi_list);
    let mut bold_list: Vec<String> = if bold_font { vec!["ui-bold".into()] } else { vec![] };
    bold_list.extend(base.iter().cloned());
    fonts.families.insert(bold(), bold_list);
    if mono_font {
        let m = fonts.families.entry(FontFamily::Monospace).or_default();
        m.insert(0, "mono".into());
        if symbols {
            m.push("symbols".into());
        }
    }
    ctx.set_fonts(fonts);
}

pub fn style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = SURFACE;
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.extreme_bg_color = FIELD;
    v.faint_bg_color = SURFACE;
    v.override_text_color = Some(TEXT);
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = ACCENT.gamma_multiply(0.45);
    v.selection.stroke = Stroke::new(1.0, TEXT);
    v.text_cursor.stroke = Stroke::new(1.5, TEXT);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.inactive.bg_fill = FIELD;
    v.widgets.inactive.weak_bg_fill = FIELD;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_HI);
    v.widgets.hovered.bg_fill = BORDER_HI;
    v.widgets.hovered.weak_bg_fill = BORDER_HI;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HI);
    v.widgets.active.bg_stroke = Stroke::new(1.0, TEXT_3);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.active.fg_stroke = Stroke::new(1.0, TEXT);
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = egui::CornerRadius::same(R_CTRL);
        w.expansion = 0.0;
    }
    v.popup_shadow = egui::Shadow {
        offset: [0, 10],
        blur: 30,
        spread: 0,
        color: Color32::from_black_alpha(220),
    };
    v.window_shadow = v.popup_shadow;
    ctx.set_visuals(v);
    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 0.0);
        s.spacing.button_padding = egui::vec2(12.0, 6.0);
        s.spacing.scroll = egui::style::ScrollStyle {
            bar_width: 6.0,
            floating: true,
            floating_width: 6.0,
            floating_allocated_width: 0.0,
            ..egui::style::ScrollStyle::floating()
        };
        s.text_styles.insert(egui::TextStyle::Body, f(13.5));
        s.text_styles.insert(egui::TextStyle::Button, f(13.5));
        s.text_styles.insert(egui::TextStyle::Small, f(11.5));
        s.text_styles.insert(egui::TextStyle::Monospace, mono(12.5));
        s.interaction.tooltip_delay = 0.4;
    });
}
