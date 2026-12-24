//! The look of the app: colours, spacing and text sizes for both the dark
//! and the light system theme, plus small painted widgets shared by pages.

use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Frame, Margin, Response, RichText, Sense, Stroke, TextStyle,
    Theme, Ui, Vec2, Visuals,
};

use crate::transcript::Speaker;

pub const ME_COLOR: Color32 = Color32::from_rgb(64, 132, 238);
pub const OTHERS_COLOR: Color32 = Color32::from_rgb(232, 142, 40);
pub const RECORD_RED: Color32 = Color32::from_rgb(228, 58, 52);
pub const READY_GREEN: Color32 = Color32::from_rgb(52, 168, 90);
/// Behind find-in-transcript results.
pub const FIND_HIGHLIGHT: Color32 = Color32::from_rgb(255, 201, 40);

/// Rounding for buttons and inputs; cards are a little rounder.
const WIDGET_RADIUS: u8 = 7;
const CARD_RADIUS: u8 = 10;

pub fn speaker_color(s: Speaker) -> Color32 {
    match s {
        Speaker::Me => ME_COLOR,
        Speaker::Others => OTHERS_COLOR,
    }
}

/// Colours for the speakers of an imported recording, by when they first
/// speak; after the last one they repeat.
const NAMED_COLORS: [Color32; 6] = [
    Color32::from_rgb(64, 132, 238),
    Color32::from_rgb(232, 142, 40),
    Color32::from_rgb(46, 166, 120),
    Color32::from_rgb(196, 90, 200),
    Color32::from_rgb(214, 84, 84),
    Color32::from_rgb(40, 160, 190),
];

/// The `i`th named speaker's colour.
pub fn named_color(i: usize) -> Color32 {
    NAMED_COLORS[i % NAMED_COLORS.len()]
}

/// Colours that differ between dark and light mode.
struct Palette {
    accent: Color32,
    panel: Color32,
    sidebar: Color32,
    card: Color32,
    card_stroke: Color32,
    button: Color32,
    button_hover: Color32,
    extreme: Color32,
}

fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            accent: Color32::from_rgb(122, 124, 255),
            panel: Color32::from_rgb(28, 28, 32),
            sidebar: Color32::from_rgb(21, 21, 25),
            card: Color32::from_rgb(37, 37, 43),
            card_stroke: Color32::from_rgb(50, 50, 58),
            button: Color32::from_rgb(52, 52, 61),
            button_hover: Color32::from_rgb(64, 64, 75),
            extreme: Color32::from_rgb(18, 18, 22),
        }
    } else {
        Palette {
            accent: Color32::from_rgb(84, 80, 230),
            panel: Color32::from_rgb(245, 245, 248),
            sidebar: Color32::from_rgb(234, 234, 239),
            card: Color32::WHITE,
            card_stroke: Color32::from_rgb(224, 224, 231),
            button: Color32::from_rgb(232, 232, 238),
            button_hover: Color32::from_rgb(220, 220, 229),
            extreme: Color32::WHITE,
        }
    }
}

/// The accent colour for the current theme.
pub fn accent(ui: &Ui) -> Color32 {
    palette(ui.visuals().dark_mode).accent
}

/// Styles both themes; egui keeps following the system's dark/light setting.
pub fn apply(ctx: &egui::Context) {
    for theme in [Theme::Dark, Theme::Light] {
        ctx.style_mut_of(theme, |style| {
            style.text_styles = [
                (TextStyle::Small, FontId::new(11.5, FontFamily::Proportional)),
                (TextStyle::Body, FontId::new(14.5, FontFamily::Proportional)),
                (TextStyle::Button, FontId::new(14.0, FontFamily::Proportional)),
                (TextStyle::Heading, FontId::new(21.0, FontFamily::Proportional)),
                (TextStyle::Monospace, FontId::new(12.5, FontFamily::Monospace)),
            ]
            .into();
            let spacing = &mut style.spacing;
            spacing.item_spacing = Vec2::new(8.0, 7.0);
            spacing.button_padding = Vec2::new(11.0, 5.0);
            spacing.interact_size.y = 26.0;
            spacing.menu_margin = Margin::same(8);
            spacing.window_margin = Margin::same(12);
            spacing.combo_width = 180.0;
            style_visuals(&mut style.visuals, theme == Theme::Dark);
        });
    }
}

fn style_visuals(v: &mut Visuals, dark: bool) {
    let p = palette(dark);
    v.panel_fill = p.panel;
    v.window_fill = p.card;
    v.window_stroke = Stroke::new(1.0, p.card_stroke);
    v.window_corner_radius = CornerRadius::same(CARD_RADIUS);
    v.menu_corner_radius = CornerRadius::same(WIDGET_RADIUS);
    v.extreme_bg_color = p.extreme;
    v.faint_bg_color = p.card;
    v.hyperlink_color = p.accent;
    v.selection.bg_fill = p.accent.gamma_multiply(if dark { 0.45 } else { 0.3 });
    v.selection.stroke = Stroke::new(1.0, p.accent);
    v.error_fg_color = RECORD_RED;
    v.slider_trailing_fill = true;

    let w = &mut v.widgets;
    for state in [
        &mut w.noninteractive,
        &mut w.inactive,
        &mut w.hovered,
        &mut w.active,
        &mut w.open,
    ] {
        state.corner_radius = CornerRadius::same(WIDGET_RADIUS);
    }
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.card_stroke);
    w.inactive.weak_bg_fill = p.button;
    w.inactive.bg_fill = p.button;
    w.inactive.bg_stroke = Stroke::NONE;
    w.hovered.weak_bg_fill = p.button_hover;
    w.hovered.bg_fill = p.button_hover;
    w.hovered.bg_stroke = Stroke::new(1.0, p.accent.gamma_multiply(0.6));
    w.hovered.expansion = 0.0;
    w.active.weak_bg_fill = p.accent.gamma_multiply(0.35);
    w.active.bg_fill = p.accent.gamma_multiply(0.35);
    w.active.bg_stroke = Stroke::new(1.0, p.accent);
    w.active.expansion = 0.0;
    w.open.weak_bg_fill = p.button_hover;
}

/// A rounded panel with a subtle fill and outline, for grouping content.
pub fn card(ui: &Ui) -> Frame {
    let p = palette(ui.visuals().dark_mode);
    Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.card_stroke))
        .corner_radius(CARD_RADIUS)
        .inner_margin(Margin::same(16))
}

/// The navigation sidebar, a shade apart from the content.
pub fn sidebar_frame(ui: &Ui) -> Frame {
    let p = palette(ui.visuals().dark_mode);
    Frame::new().fill(p.sidebar).inner_margin(Margin::symmetric(10, 14))
}

/// The content area next to the sidebar.
pub fn content_frame(ui: &Ui) -> Frame {
    let p = palette(ui.visuals().dark_mode);
    Frame::new().fill(p.panel).inner_margin(Margin::same(18))
}

/// A card title.
pub fn card_title(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(16.5).strong());
    ui.add_space(4.0);
}

/// A small rounded label with a tinted background, e.g. "In use".
pub fn pill(ui: &mut Ui, text: &str, color: Color32) -> Response {
    Frame::new()
        .fill(color.gamma_multiply(0.16))
        .corner_radius(9)
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| ui.label(RichText::new(text).size(12.0).strong().color(color)))
        .response
}

/// A fixed-width speaker pill, so transcript text lines up. `width` is the
/// same for every line of a transcript (see `pill_width`), and `text` the
/// label as `fit_label` made it fit.
pub fn speaker_pill(ui: &mut Ui, text: &str, color: Color32, width: f32, faded: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::click());
    let alpha = if faded { 0.5 } else { 1.0 };
    ui.painter().rect_filled(rect, 10, color.gamma_multiply(0.16 * alpha));
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        FontId::proportional(12.0),
        color.gamma_multiply(alpha),
    );
    response
}

/// `label`, cut short with "…" when it is too long for a pill of `width`.
pub fn fit_label(ui: &Ui, label: &str, width: f32) -> String {
    let font = FontId::proportional(12.0);
    let fits = |s: &str| {
        ui.painter()
            .layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE)
            .size()
            .x
            <= width - 12.0
    };
    if fits(label) {
        return label.to_string();
    }
    let chars: Vec<char> = label.chars().collect();
    let cut = |n: usize| format!("{}…", chars[..n].iter().collect::<String>());
    let mut n = chars.len();
    while n > 1 && !fits(&cut(n)) {
        n -= 1;
    }
    cut(n)
}

/// A pill wide enough for the longest of `labels`, within limits.
pub fn pill_width<'a>(ui: &Ui, labels: impl IntoIterator<Item = &'a str>) -> f32 {
    let font = FontId::proportional(12.0);
    let widest = labels
        .into_iter()
        .map(|l| {
            ui.painter()
                .layout_no_wrap(l.to_string(), font.clone(), Color32::WHITE)
                .size()
                .x
        })
        .fold(0.0_f32, f32::max);
    (widest + 16.0).clamp(62.0, 120.0)
}

/// A slim rounded level meter; `level` is 0..=1.
pub fn level_meter(ui: &mut Ui, level: f32, color: Color32, width: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 6.0), Sense::hover());
    let p = palette(ui.visuals().dark_mode);
    ui.painter().rect_filled(rect, 3, p.button);
    let level = level.clamp(0.0, 1.0);
    if level > 0.0 {
        let mut fill = rect;
        fill.set_width((rect.width() * level).max(rect.height()));
        ui.painter().rect_filled(fill, 3, color);
    }
}

/// The round record button: a red dot to start, a red square to stop.
pub fn record_button(ui: &mut Ui, recording: bool, enabled: bool) -> Response {
    let size = 46.0;
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), sense);
    let p = palette(ui.visuals().dark_mode);
    let center = rect.center();
    let hovered = enabled && response.hovered();
    let red = match (enabled, hovered) {
        (false, _) => ui.visuals().weak_text_color(),
        (true, true) => Color32::from_rgb(244, 82, 74),
        (true, false) => RECORD_RED,
    };
    let painter = ui.painter();
    painter.circle_filled(center, size / 2.0, if hovered { p.button_hover } else { p.button });
    painter.circle_stroke(center, size / 2.0 - 1.0, Stroke::new(1.5, red.gamma_multiply(0.5)));
    if recording {
        let square = egui::Rect::from_center_size(center, Vec2::splat(16.0));
        painter.rect_filled(square, 4, red);
    } else {
        painter.circle_filled(center, 11.0, red);
    }
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}
