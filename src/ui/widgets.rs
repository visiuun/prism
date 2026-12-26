//! Hand-drawn controls matching Prism's OLED look.

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Rect, Response, Sense, Stroke, StrokeKind, Ui, pos2, vec2};

use super::theme::*;

pub fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

pub fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(R_CARD)
        .inner_margin(egui::Margin::same(18))
}

/// Single-line label with a fixed font and colour.
pub fn text(ui: &mut Ui, s: impl Into<String>, font: FontId, color: Color32) -> Response {
    ui.add(egui::Label::new(egui::RichText::new(s.into()).font(font).color(color)).selectable(false))
}

/// Wrapping hint text.
pub fn hint(ui: &mut Ui, s: &str) {
    ui.add(
        egui::Label::new(egui::RichText::new(s).font(f(11.5)).color(TEXT_3))
            .wrap()
            .selectable(false),
    );
}

pub fn field_label(ui: &mut Ui, s: &str) {
    text(ui, s.to_uppercase(), fb(10.5), TEXT_3);
}

/// Pill switch (40×22).
pub fn switch(ui: &mut Ui, on: &mut bool) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(vec2(40.0, 22.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_with_time(resp.id, *on, 0.12);
    let p = ui.painter();
    p.rect_filled(rect, 11.0, lerp_color(BORDER_HI, ACCENT, t));
    let x = egui::lerp(rect.left() + 11.0..=rect.right() - 11.0, t);
    let knob = if resp.hovered() && ui.is_enabled() { Color32::WHITE } else { TEXT };
    p.circle_filled(pos2(x, rect.center().y), 8.0, knob);
    if ui.is_enabled() {
        resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    resp
}

/// Title (+ optional wrapping hint) on the left, switch on the right.
pub fn toggle_row(ui: &mut Ui, title: &str, hint_text: Option<&str>, on: &mut bool) -> bool {
    let w = ui.available_width();
    let mut changed = false;
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing = vec2(12.0, 0.0);
        ui.vertical(|ui| {
            ui.set_width(w - 52.0);
            ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
            text(ui, title, f(13.5), TEXT);
            if let Some(h) = hint_text {
                hint(ui, h);
            }
        });
        ui.vertical(|ui| {
            ui.add_space(if hint_text.is_some() { 6.0 } else { 0.0 });
            changed = switch(ui, on).changed();
        });
    });
    changed
}

/// Segmented control over (label, value) pairs. Returns true when the value changed.
pub fn segmented<T: PartialEq + Clone>(ui: &mut Ui, value: &mut T, options: &[(&str, T)]) -> bool {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 34.0), Sense::hover());
    let enabled = ui.is_enabled();
    let p = ui.painter().clone();
    p.rect_filled(rect, R_CTRL, FIELD);
    let n = options.len().max(1) as f32;
    let seg_w = (rect.width() - 6.0) / n;
    let mut changed = false;
    for (i, (label, v)) in options.iter().enumerate() {
        let r = Rect::from_min_size(
            pos2(rect.left() + 3.0 + seg_w * i as f32, rect.top() + 3.0),
            vec2(seg_w, rect.height() - 6.0),
        );
        let id = ui.scope_id().with(("seg", i, label));
        let resp = ui.interact(r, id, Sense::click());
        let selected = *value == *v;
        if resp.clicked() && !selected {
            *value = v.clone();
            changed = true;
        }
        let fill = if selected {
            if !enabled {
                BORDER_HI
            } else if resp.hovered() {
                ACCENT_HOVER
            } else {
                ACCENT
            }
        } else if resp.hovered() && enabled {
            BORDER_HI
        } else {
            FIELD
        };
        p.rect_filled(r, 8.0, fill);
        let color = if selected {
            Color32::WHITE
        } else if enabled {
            TEXT
        } else {
            TEXT_3
        };
        p.text(r.center(), Align2::CENTER_CENTER, *label, f(12.5), color);
        if enabled && !selected {
            resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        }
    }
    changed
}

/// "Title ......... [80 · High]" above a slider, optional hint below.
pub fn slider_row(
    ui: &mut Ui,
    title: &str,
    value: &mut u32,
    lo: u32,
    hi: u32,
    describe: &dyn Fn(u32) -> String,
    hint_text: Option<&str>,
) -> bool {
    let w = ui.available_width();
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.set_width(w);
        text(ui, title, f(13.5), TEXT);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let label = format!("{}  ·  {}", value, describe(*value));
            let galley = ui.painter().layout_no_wrap(label, f(12.5), TEXT);
            let size = vec2(galley.size().x + 20.0, 24.0);
            let (r, _) = ui.allocate_exact_size(size, Sense::hover());
            ui.painter().rect_filled(r, 8.0, FIELD);
            ui.painter().galley(r.center() - galley.size() / 2.0, galley, TEXT);
        });
    });
    ui.add_space(6.0);
    // Slider: rail, accent fill, white knob.
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 22.0), Sense::click_and_drag());
    let rail = Rect::from_min_max(
        pos2(rect.left() + 9.0, rect.center().y - 2.0),
        pos2(rect.right() - 9.0, rect.center().y + 2.0),
    );
    if (resp.dragged() || resp.clicked()) && ui.is_enabled() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let t = ((pos.x - rail.left()) / rail.width()).clamp(0.0, 1.0);
            let v = (lo as f32 + t * (hi - lo) as f32).round() as u32;
            if v != *value {
                *value = v;
                changed = true;
            }
        }
    }
    let t = (*value - lo) as f32 / (hi - lo).max(1) as f32;
    let x = egui::lerp(rail.left()..=rail.right(), t);
    let p = ui.painter();
    p.rect_filled(rail, 2.0, BORDER_HI);
    p.rect_filled(Rect::from_min_max(rail.min, pos2(x, rail.max.y)), 2.0, ACCENT);
    let knob = if (resp.hovered() || resp.dragged()) && ui.is_enabled() {
        Color32::WHITE
    } else {
        TEXT
    };
    p.circle_filled(pos2(x, rect.center().y), 9.0, knob);
    if let Some(h) = hint_text {
        ui.add_space(4.0);
        hint(ui, h);
    }
    changed
}

#[derive(Clone, Copy, PartialEq)]
pub enum Btn {
    Primary,
    Secondary,
    Danger,
    Ghost,
    GhostDanger,
    /// Regular-weight secondary button that sits next to a text field.
    Field,
}

/// Rounded button. `width` 0 sizes to the text.
pub fn button(ui: &mut Ui, label: &str, kind: Btn, width: f32, height: f32, enabled: bool) -> Response {
    let font = match kind {
        Btn::Ghost | Btn::GhostDanger | Btn::Field => f(12.5),
        _ => fb(13.5),
    };
    let galley = ui.painter().layout_no_wrap(label.to_string(), font.clone(), TEXT);
    let w = if width > 0.0 { width } else { galley.size().x + 26.0 };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, height), if enabled { Sense::click() } else { Sense::hover() });
    let hovered = resp.hovered() && enabled && ui.is_enabled();
    let radius = if height >= 38.0 { 12.0 } else { R_CTRL as f32 };
    let (fill, stroke, color) = match (kind, enabled) {
        (Btn::Primary, true) => (if hovered { ACCENT_HOVER } else { ACCENT }, None, Color32::WHITE),
        (Btn::Primary, false) => (FIELD, None, Color32::from_rgb(0x7a, 0x7a, 0x82)),
        (Btn::Secondary, e) => (
            if hovered { BORDER_HI } else { FIELD },
            Some(BORDER_HI),
            if e { TEXT } else { TEXT_3 },
        ),
        (Btn::Danger, e) => (
            if hovered { DANGER_HOVER } else { FIELD },
            Some(BORDER_HI),
            if e { RED } else { TEXT_3 },
        ),
        (Btn::Ghost, _) => (if hovered { BORDER_HI } else { FIELD }, Some(BORDER_HI), TEXT_2),
        (Btn::Field, e) => (
            if hovered { BORDER_HI } else { RAISED },
            Some(BORDER_HI),
            if e { TEXT } else { TEXT_3 },
        ),
        (Btn::GhostDanger, _) => (if hovered { DANGER_HOVER } else { FIELD }, Some(BORDER_HI), RED),
    };
    let p = ui.painter();
    p.rect(
        rect,
        CornerRadius::same(radius as u8),
        fill,
        stroke.map(|c| Stroke::new(1.0, c)).unwrap_or(Stroke::NONE),
        StrokeKind::Inside,
    );
    p.text(rect.center(), Align2::CENTER_CENTER, label, font, color);
    if hovered {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Rounded progress bar. `indeterminate` animates a sliding segment.
pub fn progress_bar(ui: &mut Ui, frac: f32, height: f32, color: Color32, indeterminate: bool) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, height), Sense::hover());
    let p = ui.painter();
    let r = height / 2.0;
    p.rect_filled(rect, r, BORDER);
    if indeterminate {
        let t = (ui.input(|i| i.time) * 0.8).fract() as f32;
        let seg = rect.width() * 0.3;
        let x0 = rect.left() - seg + (rect.width() + seg) * t;
        let r2 = Rect::from_min_max(
            pos2(x0.max(rect.left()), rect.top()),
            pos2((x0 + seg).min(rect.right()), rect.bottom()),
        );
        if r2.width() > 0.0 {
            p.rect_filled(r2, r, color);
        }
    } else if frac > 0.0 {
        let fill = Rect::from_min_max(
            rect.min,
            pos2(rect.left() + (rect.width() * frac.clamp(0.0, 1.0)).max(height), rect.bottom()),
        );
        p.rect_filled(fill, r, color);
    }
}

/// Header chip: ● KEY value.
pub fn chip(ui: &mut Ui, key: &str, value: &str, dot: Color32) {
    let kg = ui.painter().layout_no_wrap(key.to_string(), f(11.5), TEXT_3);
    let vg = ui.painter().layout_no_wrap(value.to_string(), f(11.5), TEXT);
    let w = 12.0 + 8.0 + 6.0 + kg.size().x + 6.0 + vg.size().x + 12.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, 28.0), Sense::hover());
    let p = ui.painter();
    p.rect(rect, 14.0, RAISED, Stroke::new(1.0, BORDER), StrokeKind::Inside);
    let cy = rect.center().y;
    p.circle_filled(pos2(rect.left() + 16.0, cy), 3.5, dot);
    let kx = rect.left() + 26.0;
    p.galley(pos2(kx, cy - kg.size().y / 2.0), kg.clone(), TEXT_3);
    p.galley(pos2(kx + kg.size().x + 6.0, cy - vg.size().y / 2.0), vg, TEXT);
}

/// Stat tile: CAPS label, big value, small caption.
pub fn stat_tile(ui: &mut Ui, label: &str, value: &str, sub: &str, color: Color32) {
    card_frame()
        .inner_margin(egui::Margin {
            left: 16,
            right: 16,
            top: 14,
            bottom: 12,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
            field_label(ui, label);
            ui.add_space(4.0);
            text(ui, value, fb(25.0), color);
            text(ui, if sub.is_empty() { " " } else { sub }, f(11.5), TEXT_3);
        });
}

pub fn ellipsize(s: &str, limit: usize) -> String {
    if s.chars().count() <= limit {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(limit.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}
