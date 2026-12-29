//! Oxide UI — egui/eframe shell + player overlay + library browser.
//!
//! A local-only, Kodi-style media center: scan folders into a SQLite library
//! (metadata from NFO sidecars and embedded tags via `ffprobe`), browse the
//! library as a card grid, and play any entry with the `ffmpeg` sidecar
//! decoder (video frames → egui texture, audio PCM → rodio).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use egui::{
    pos2, vec2, Align, Align2, Color32, CursorIcon, FontFamily, FontId, Layout, Margin, Pos2, Rect,
    Response, RichText, Rounding, Sense, Stroke, TextStyle, Ui,
};

use oxide_core::decode::{
    self, AudioPlayer, Cue, MediaInfo, SubtitleTrack, VideoDecoder, VideoFrame,
};
use oxide_core::library::{
    self, Library, MediaEntry, MediaKind, ScanReport, ScrapeOptions, TmdbClient,
};

/// Hardware video decoder requested for the sidecar (Windows D3D11 Video API —
/// works on AMD/Intel/NVIDIA). If a session spawned with it emits no frames,
/// playback automatically retries with software decoding.
const VIDEO_HWACCEL: Option<&str> = Some("d3d11va");

// ---------------------------------------------------------------------------
// Theme palette
// ---------------------------------------------------------------------------

/// Window/panel background (deepest layer).
const BG: Color32 = Color32::from_rgb(10, 12, 18);
/// Central panel background, slightly lifted from the window edge.
const BG_PANEL: Color32 = Color32::from_rgb(14, 16, 24);
/// Card / bar surface.
const SURFACE: Color32 = Color32::from_rgb(21, 24, 35);
/// Raised control surface (secondary buttons, inputs).
const SURFACE_RAISED: Color32 = Color32::from_rgb(29, 33, 47);
/// Hovered control surface.
const SURFACE_HOVER: Color32 = Color32::from_rgb(41, 46, 65);
/// Text input background.
const INPUT_BG: Color32 = Color32::from_rgb(15, 18, 27);
/// Hairline borders.
const BORDER: Color32 = Color32::from_rgb(39, 44, 61);
/// Emphasised border (hover, active fields).
const BORDER_STRONG: Color32 = Color32::from_rgb(64, 72, 98);
const TEXT: Color32 = Color32::from_rgb(235, 238, 247);
const TEXT_DIM: Color32 = Color32::from_rgb(164, 172, 194);
const TEXT_MUTED: Color32 = Color32::from_rgb(120, 129, 153);
/// Accent colour for selection, hover strokes and the brand mark: a
/// blue-violet that reads on both the dark panels and over poster art.
const ACCENT: Color32 = Color32::from_rgb(108, 124, 255);
const ACCENT_HOVER: Color32 = Color32::from_rgb(134, 148, 255);
const ACCENT_PRESSED: Color32 = Color32::from_rgb(84, 99, 224);
/// Lighter accent for text/links on dark fills.
const ACCENT_LIGHT: Color32 = Color32::from_rgb(164, 174, 255);
/// Translucent accent fill (premultiplied: ~40/255 of the accent colour).
const ACCENT_SOFT: Color32 = Color32::from_rgba_premultiplied(17, 19, 40, 40);
const GOLD: Color32 = Color32::from_rgb(247, 197, 86);
const DANGER: Color32 = Color32::from_rgb(240, 96, 108);
const DANGER_HOVER: Color32 = Color32::from_rgb(255, 124, 134);
const DANGER_PRESSED: Color32 = Color32::from_rgb(206, 76, 88);
const SUCCESS: Color32 = Color32::from_rgb(96, 211, 156);
const WARN: Color32 = Color32::from_rgb(245, 180, 84);

/// Height reserved for the transport bar when its controls are hidden
/// (fullscreen idle), so the picture does not resize when the bar appears
/// on mouse movement. Matches the two-row bar's rendered height.
const TRANSPORT_BAR_H: f32 = 98.0;

/// How much of a track's tail may remain before its gapless successor is
/// queued into the audio sink. Long enough to probe + spawn the successor
/// sidecar, short enough that its feeder doesn't buffer much audio.
const GAPLESS_PRELOAD_SECS: f64 = 3.0;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Oxide")
            .with_icon(app_icon())
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([820.0, 540.0]),
        // Frame pacing requests repaints at media frame boundaries;
        // vsync ties the actual present to the display refresh so those
        // boundaries don't tear against the panel. (eframe defaults to
        // true; stated explicitly because playback steadiness depends on it.)
        vsync: true,
        ..Default::default()
    };
    eframe::run_native(
        "Oxide",
        options,
        Box::new(|cc| {
            install_fonts(&cc.egui_ctx);
            oxide_style(&cc.egui_ctx);
            Ok(Box::new(App::default()))
        }),
    )
}

/// Load Segoe UI + Cascadia Mono from the Windows font directory and put
/// them at the front of egui's default families, keeping egui's bundled
/// fonts (and emoji fallbacks) behind them for glyphs they do not cover.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let dir = Path::new(r"C:\Windows\Fonts");
    let read = |name: &str| std::fs::read(dir.join(name)).ok();
    if let Some(bytes) = read("segoeui.ttf") {
        fonts
            .font_data
            .insert("oxide-segoe".to_owned(), egui::FontData::from_owned(bytes));
        if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
            family.insert(0, "oxide-segoe".to_owned());
        }
    }
    if let Some(bytes) = read("CascadiaMono.ttf").or_else(|| read("consola.ttf")) {
        fonts
            .font_data
            .insert("oxide-mono".to_owned(), egui::FontData::from_owned(bytes));
        if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
            family.insert(0, "oxide-mono".to_owned());
        }
    }
    ctx.set_fonts(fonts);
}

/// Install the Oxide visuals plus typography/spacing.
fn oxide_style(ctx: &egui::Context) {
    ctx.set_visuals(oxide_visuals());
    ctx.style_mut(|style| {
        style.text_styles.insert(
            TextStyle::Heading,
            FontId::new(21.0, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Body,
            FontId::new(13.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Button,
            FontId::new(13.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Small,
            FontId::new(11.0, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Monospace,
            FontId::new(12.5, FontFamily::Monospace),
        );
        style.spacing.item_spacing = vec2(8.0, 6.0);
        style.spacing.button_padding = vec2(12.0, 6.0);
        style.spacing.interact_size = vec2(40.0, 30.0);
        style.spacing.window_margin = Margin::same(16.0);
        style.spacing.menu_margin = Margin::same(6.0);
        style.spacing.scroll.bar_width = 9.0;
        style.spacing.scroll.floating = true;
        style.spacing.scroll.floating_width = 4.0;
        style.spacing.scroll.bar_inner_margin = 4.0;
    });
}

/// The Oxide dark theme: deep charcoal panels so poster art and video carry
/// the colour, one indigo accent for selection/interaction, and softer
/// rounding than stock egui.
fn oxide_visuals() -> egui::Visuals {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG_PANEL;
    v.window_fill = SURFACE;
    v.faint_bg_color = SURFACE_RAISED;
    v.extreme_bg_color = INPUT_BG;
    v.code_bg_color = SURFACE_RAISED;
    v.hyperlink_color = ACCENT_LIGHT;
    v.warn_fg_color = WARN;
    v.error_fg_color = DANGER;
    v.selection.bg_fill = ACCENT_PRESSED;
    v.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.window_rounding = Rounding::same(14.0);
    v.menu_rounding = Rounding::same(10.0);
    v.window_stroke = Stroke::new(1.0_f32, BORDER);
    v.window_shadow = egui::epaint::Shadow {
        offset: vec2(0.0, 14.0),
        blur: 36.0,
        spread: 0.0,
        color: Color32::from_black_alpha(150),
    };
    v.popup_shadow = egui::epaint::Shadow {
        offset: vec2(0.0, 8.0),
        blur: 24.0,
        spread: 0.0,
        color: Color32::from_black_alpha(130),
    };
    v.slider_trailing_fill = true;
    v.interact_cursor = Some(CursorIcon::PointingHand);
    let rounding = Rounding::same(8.0);
    let button = |bg: Color32, fg: Color32, border: Color32| egui::style::WidgetVisuals {
        bg_fill: bg,
        weak_bg_fill: bg,
        bg_stroke: Stroke::new(1.0_f32, border),
        fg_stroke: Stroke::new(1.0_f32, fg),
        rounding,
        expansion: 0.0,
    };
    v.widgets.noninteractive = egui::style::WidgetVisuals {
        bg_fill: SURFACE,
        // NOTE: this colour is also egui's `fade_out_to_color` — every
        // disabled widget (and hint text) is tinted toward it. It must stay
        // opaque/dark so disabled controls stay legible.
        weak_bg_fill: Color32::from_rgb(25, 29, 41),
        bg_stroke: Stroke::new(1.0_f32, BORDER),
        fg_stroke: Stroke::new(1.0_f32, TEXT),
        rounding,
        expansion: 0.0,
    };
    v.widgets.inactive = button(SURFACE_RAISED, TEXT, BORDER);
    v.widgets.hovered = button(SURFACE_HOVER, Color32::WHITE, BORDER_STRONG);
    v.widgets.active = button(ACCENT_PRESSED, Color32::WHITE, ACCENT);
    v.widgets.open = button(SURFACE_HOVER, Color32::WHITE, BORDER_STRONG);
    v
}

/// Procedural 64×64 window/taskbar icon: an indigo gradient rounded square
/// with a white play triangle (generated in-code so no asset ships along).
fn app_icon() -> egui::IconData {
    const S: u32 = 64;
    const R: f32 = 13.0; // corner radius
    let mut rgba = vec![0u8; (S * S * 4) as usize];
    for y in 0..S {
        for x in 0..S {
            // Rounded-corner cutouts stay transparent.
            let (cx, cy) = (x as f32, y as f32);
            let corner = (cx < R && cy < R && (cx - R).powi(2) + (cy - R).powi(2) > R * R)
                || (cx > S as f32 - R && cy < R && (cx - (S as f32 - R)).powi(2) + (cy - R).powi(2) > R * R)
                || (cx < R && cy > S as f32 - R && (cx - R).powi(2) + (cy - (S as f32 - R)).powi(2) > R * R)
                || (cx > S as f32 - R && cy > S as f32 - R && (cx - (S as f32 - R)).powi(2) + (cy - (S as f32 - R)).powi(2) > R * R);
            if corner {
                continue;
            }
            // Play triangle: apex at (46, 32), base x=25 from y=19..45.
            let in_triangle = cx >= 25.0
                && cx <= 46.0
                && (cy - 32.0).abs() <= 13.0 * (46.0 - cx) / 21.0;
            let i = ((y * S + x) * 4) as usize;
            let out = &mut rgba[i..i + 4];
            if in_triangle {
                out.copy_from_slice(&[245, 246, 255, 255]);
            } else {
                let t = (x + y) as f32 / (2.0 * S as f32);
                let lerp = |a: f32, b: f32| (a + (b - a) * t).round() as u8;
                out.copy_from_slice(&[
                    lerp(96.0, 44.0),
                    lerp(108.0, 52.0),
                    lerp(235.0, 165.0),
                    255,
                ]);
            }
        }
    }
    egui::IconData {
        rgba,
        width: S,
        height: S,
    }
}

// ---------------------------------------------------------------------------
// UI kit: painted icons, buttons, chips, inputs, sliders
// ---------------------------------------------------------------------------

/// Vector icons painted with egui shapes, so they stay crisp at any DPI and
/// never depend on emoji/unicode glyph coverage in the loaded fonts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Icon {
    Play,
    Pause,
    Replay,
    Stop,
    Prev,
    Next,
    Fullscreen,
    ExitFullscreen,
    Volume,
    Mute,
    Search,
    Close,
    Minus,
    Plus,
    Folder,
    FolderPlus,
    Refresh,
    Sparkle,
    Check,
    Film,
    Music,
    Key,
    Warning,
    Cc,
    Repeat,
    Shuffle,
}

/// Paint `icon` centred in `rect`, scaled to the smaller side.
fn paint_icon(painter: &egui::Painter, icon: Icon, rect: Rect, color: Color32) {
    let w = rect.width().min(rect.height());
    if w <= 0.0 {
        return;
    }
    let p = |x: f32, y: f32| rect.min + vec2(rect.width() * x, rect.height() * y);
    let sw = (w * 0.095).clamp(1.3, 2.4);
    let stroke = Stroke::new(sw, color);
    let line = |pts: Vec<Pos2>| painter.add(egui::Shape::line(pts, stroke));
    let poly = |pts: Vec<Pos2>| {
        painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
    };
    let arc = |center: Pos2, radius: f32, a0: f32, a1: f32, steps: usize| {
        let mut pts = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let a = a0 + (a1 - a0) * t;
            pts.push(center + vec2(a.cos(), a.sin()) * radius);
        }
        painter.add(egui::Shape::line(pts, stroke));
    };
    match icon {
        Icon::Play => poly(vec![p(0.30, 0.19), p(0.80, 0.50), p(0.30, 0.81)]),
        Icon::Pause => {
            let r = Rounding::same(w * 0.035);
            painter.rect_filled(Rect::from_min_max(p(0.26, 0.19), p(0.43, 0.81)), r, color);
            painter.rect_filled(Rect::from_min_max(p(0.57, 0.19), p(0.74, 0.81)), r, color);
        }
        Icon::Replay | Icon::Refresh => {
            let center = p(0.5, 0.51);
            let radius = w * 0.30;
            let start = -std::f32::consts::FRAC_PI_2 + 0.62;
            let sweep = std::f32::consts::TAU - 0.72;
            arc(center, radius, start, start + sweep, 30);
            let a_end = start + sweep;
            let radial = vec2(a_end.cos(), a_end.sin());
            let tangent = vec2(-a_end.sin(), a_end.cos());
            let end = center + radial * radius;
            poly(vec![
                end + tangent * (w * 0.17),
                end - tangent * (w * 0.03) + radial * (w * 0.12),
                end - tangent * (w * 0.03) - radial * (w * 0.12),
            ]);
        }
        Icon::Stop => {
            painter.rect_filled(
                Rect::from_min_max(p(0.25, 0.25), p(0.75, 0.75)),
                Rounding::same(w * 0.10),
                color,
            );
        }
        Icon::Prev => {
            poly(vec![p(0.82, 0.22), p(0.82, 0.78), p(0.46, 0.50)]);
            painter.rect_filled(
                Rect::from_min_max(p(0.18, 0.22), p(0.30, 0.78)),
                Rounding::same(w * 0.03),
                color,
            );
        }
        Icon::Next => {
            poly(vec![p(0.18, 0.22), p(0.18, 0.78), p(0.54, 0.50)]);
            painter.rect_filled(
                Rect::from_min_max(p(0.70, 0.22), p(0.82, 0.78)),
                Rounding::same(w * 0.03),
                color,
            );
        }
        Icon::Minus => {
            line(vec![p(0.24, 0.50), p(0.76, 0.50)]);
        }
        Icon::Plus => {
            line(vec![p(0.24, 0.50), p(0.76, 0.50)]);
            line(vec![p(0.50, 0.24), p(0.50, 0.76)]);
        }
        Icon::Fullscreen => {
            line(vec![p(0.16, 0.38), p(0.16, 0.16), p(0.38, 0.16)]);
            line(vec![p(0.62, 0.16), p(0.84, 0.16), p(0.84, 0.38)]);
            line(vec![p(0.84, 0.62), p(0.84, 0.84), p(0.62, 0.84)]);
            line(vec![p(0.38, 0.84), p(0.16, 0.84), p(0.16, 0.62)]);
        }
        Icon::ExitFullscreen => {
            line(vec![p(0.16, 0.34), p(0.34, 0.34), p(0.34, 0.16)]);
            line(vec![p(0.66, 0.16), p(0.66, 0.34), p(0.84, 0.34)]);
            line(vec![p(0.84, 0.66), p(0.66, 0.66), p(0.66, 0.84)]);
            line(vec![p(0.34, 0.84), p(0.34, 0.66), p(0.16, 0.66)]);
        }
        Icon::Volume | Icon::Mute => {
            poly(vec![
                p(0.12, 0.40),
                p(0.27, 0.40),
                p(0.45, 0.23),
                p(0.45, 0.77),
                p(0.27, 0.60),
                p(0.12, 0.60),
            ]);
            if icon == Icon::Mute {
                line(vec![p(0.60, 0.38), p(0.84, 0.62)]);
                line(vec![p(0.84, 0.38), p(0.60, 0.62)]);
            } else {
                let c = p(0.46, 0.50);
                arc(c, w * 0.17, -0.85, 0.85, 10);
                arc(c, w * 0.31, -0.85, 0.85, 12);
            }
        }
        Icon::Search => {
            let c = p(0.43, 0.43);
            painter.circle_stroke(c, w * 0.24, stroke);
            line(vec![p(0.61, 0.61), p(0.84, 0.84)]);
        }
        Icon::Close => {
            line(vec![p(0.24, 0.24), p(0.76, 0.76)]);
            line(vec![p(0.76, 0.24), p(0.24, 0.76)]);
        }
        Icon::Folder | Icon::FolderPlus => {
            let mut pts = vec![
                p(0.10, 0.30),
                p(0.40, 0.30),
                p(0.50, 0.41),
                p(0.90, 0.41),
                p(0.90, 0.78),
                p(0.10, 0.78),
            ];
            pts.push(p(0.10, 0.30));
            line(pts);
            if icon == Icon::FolderPlus {
                line(vec![p(0.50, 0.51), p(0.50, 0.69)]);
                line(vec![p(0.41, 0.60), p(0.59, 0.60)]);
            }
        }
        Icon::Sparkle => {
            // Two crossed convex diamonds read as a four-point sparkle.
            poly(vec![p(0.50, 0.08), p(0.62, 0.50), p(0.50, 0.92), p(0.38, 0.50)]);
            poly(vec![p(0.08, 0.50), p(0.50, 0.38), p(0.92, 0.50), p(0.50, 0.62)]);
            poly(vec![p(0.80, 0.10), p(0.86, 0.22), p(0.80, 0.34), p(0.74, 0.22)]);
        }
        Icon::Check => {
            line(vec![p(0.20, 0.53), p(0.42, 0.74), p(0.82, 0.28)]);
        }
        Icon::Film => {
            painter.rect_stroke(
                Rect::from_min_max(p(0.12, 0.20), p(0.88, 0.80)),
                Rounding::same(w * 0.10),
                stroke,
            );
            poly(vec![p(0.42, 0.35), p(0.65, 0.50), p(0.42, 0.65)]);
        }
        Icon::Music => {
            painter.circle_filled(p(0.32, 0.72), w * 0.115, color);
            painter.circle_filled(p(0.72, 0.64), w * 0.115, color);
            line(vec![p(0.42, 0.72), p(0.42, 0.26)]);
            line(vec![p(0.82, 0.64), p(0.82, 0.19)]);
            poly(vec![p(0.42, 0.24), p(0.82, 0.17), p(0.82, 0.33), p(0.42, 0.40)]);
        }
        Icon::Key => {
            painter.circle_stroke(p(0.31, 0.50), w * 0.16, stroke);
            line(vec![p(0.45, 0.50), p(0.88, 0.50)]);
            line(vec![p(0.70, 0.50), p(0.70, 0.64)]);
            line(vec![p(0.83, 0.50), p(0.83, 0.61)]);
        }
        Icon::Warning => {
            poly(vec![p(0.50, 0.10), p(0.95, 0.86), p(0.05, 0.86)]);
            let inner = BG_PANEL;
            painter.rect_filled(
                Rect::from_min_max(p(0.46, 0.34), p(0.54, 0.60)),
                Rounding::same(w * 0.035),
                inner,
            );
            painter.circle_filled(p(0.50, 0.73), w * 0.05, inner);
        }
        Icon::Cc => {
            painter.rect_stroke(
                Rect::from_min_max(p(0.08, 0.22), p(0.92, 0.78)),
                Rounding::same(w * 0.10),
                stroke,
            );
            painter.rect_filled(
                Rect::from_min_max(p(0.22, 0.54), p(0.46, 0.66)),
                Rounding::same(w * 0.03),
                color,
            );
            painter.rect_filled(
                Rect::from_min_max(p(0.54, 0.54), p(0.78, 0.66)),
                Rounding::same(w * 0.03),
                color,
            );
        }
        Icon::Repeat => {
            // Two horizontal arrows chasing each other in a loop.
            line(vec![p(0.16, 0.34), p(0.78, 0.34)]);
            poly(vec![p(0.68, 0.22), p(0.88, 0.34), p(0.68, 0.46)]);
            line(vec![p(0.84, 0.66), p(0.22, 0.66)]);
            poly(vec![p(0.32, 0.54), p(0.12, 0.66), p(0.32, 0.78)]);
        }
        Icon::Shuffle => {
            // Two crossing arrows.
            line(vec![p(0.12, 0.28), p(0.74, 0.72)]);
            poly(vec![p(0.62, 0.58), p(0.88, 0.74), p(0.74, 0.46)]);
            line(vec![p(0.12, 0.72), p(0.74, 0.28)]);
            poly(vec![p(0.62, 0.42), p(0.88, 0.26), p(0.74, 0.54)]);
        }
    }
}

/// The Oxide brand mark: indigo rounded square with a white play triangle.
fn paint_brand_mark(painter: &egui::Painter, rect: Rect) {
    let rounding = Rounding::same(rect.width() * 0.26);
    painter.rect_filled(rect, rounding, ACCENT);
    // Soft top highlight gives the flat square a little depth.
    let highlight = Rect::from_min_max(rect.min + vec2(1.0, 1.0), pos2(rect.max.x - 1.0, rect.center().y));
    painter.rect_filled(highlight, Rounding::same(rect.width() * 0.24), Color32::from_white_alpha(16));
    let tri = Rect::from_center_size(rect.center() + vec2(rect.width() * 0.025, 0.0), rect.size() * 0.62);
    paint_icon(painter, Icon::Play, tri, Color32::WHITE);
}

/// Visual family for custom buttons.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BtnKind {
    Primary,
    Secondary,
    Ghost,
    Danger,
    DangerGhost,
    /// Toggle button; `true` = currently on.
    Toggle(bool),
}

#[derive(Clone, Copy)]
struct BtnColors {
    bg: Color32,
    bg_hover: Color32,
    bg_pressed: Color32,
    border: Color32,
    border_hover: Color32,
    fg: Color32,
    fg_hover: Color32,
}

fn btn_colors(kind: BtnKind) -> BtnColors {
    match kind {
        BtnKind::Primary => BtnColors {
            bg: ACCENT,
            bg_hover: ACCENT_HOVER,
            bg_pressed: ACCENT_PRESSED,
            border: Color32::TRANSPARENT,
            border_hover: Color32::TRANSPARENT,
            fg: Color32::WHITE,
            fg_hover: Color32::WHITE,
        },
        BtnKind::Secondary => BtnColors {
            bg: SURFACE_RAISED,
            bg_hover: SURFACE_HOVER,
            bg_pressed: Color32::from_rgb(48, 54, 76),
            border: BORDER,
            border_hover: BORDER_STRONG,
            fg: TEXT,
            fg_hover: Color32::WHITE,
        },
        BtnKind::Ghost => BtnColors {
            bg: Color32::TRANSPARENT,
            bg_hover: SURFACE_RAISED,
            bg_pressed: SURFACE_HOVER,
            border: Color32::TRANSPARENT,
            border_hover: BORDER,
            fg: TEXT_DIM,
            fg_hover: TEXT,
        },
        BtnKind::Danger => BtnColors {
            bg: DANGER,
            bg_hover: DANGER_HOVER,
            bg_pressed: DANGER_PRESSED,
            border: Color32::TRANSPARENT,
            border_hover: Color32::TRANSPARENT,
            fg: Color32::WHITE,
            fg_hover: Color32::WHITE,
        },
        BtnKind::DangerGhost => BtnColors {
            bg: Color32::TRANSPARENT,
            bg_hover: Color32::from_rgba_unmultiplied(240, 96, 108, 30),
            bg_pressed: Color32::from_rgba_unmultiplied(240, 96, 108, 46),
            border: Color32::TRANSPARENT,
            border_hover: Color32::TRANSPARENT,
            fg: DANGER,
            fg_hover: DANGER_HOVER,
        },
        BtnKind::Toggle(false) => BtnColors {
            bg: SURFACE_RAISED,
            bg_hover: SURFACE_HOVER,
            bg_pressed: Color32::from_rgb(48, 54, 76),
            border: BORDER,
            border_hover: BORDER_STRONG,
            fg: TEXT_DIM,
            fg_hover: TEXT,
        },
        BtnKind::Toggle(true) => BtnColors {
            bg: ACCENT_SOFT,
            bg_hover: Color32::from_rgba_unmultiplied(108, 124, 255, 56),
            bg_pressed: ACCENT_PRESSED,
            border: ACCENT,
            border_hover: ACCENT_HOVER,
            fg: ACCENT_LIGHT,
            fg_hover: Color32::WHITE,
        },
    }
}

fn paint_button_box(
    painter: &egui::Painter,
    rect: Rect,
    kind: BtnKind,
    enabled: bool,
    hovered: bool,
    pressed: bool,
    rounding: f32,
) {
    let c = btn_colors(kind);
    let (bg, border, _) = if !enabled {
        (SURFACE, BORDER, TEXT_MUTED)
    } else if pressed {
        (c.bg_pressed, c.border_hover, c.fg_hover)
    } else if hovered {
        (c.bg_hover, c.border_hover, c.fg_hover)
    } else {
        (c.bg, c.border, c.fg)
    };
    let r = Rounding::same(rounding);
    if bg != Color32::TRANSPARENT {
        painter.rect_filled(rect, r, bg);
    }
    if border != Color32::TRANSPARENT {
        painter.rect_stroke(rect, r, Stroke::new(1.0_f32, border));
    }
}

fn button_fg(kind: BtnKind, enabled: bool, hovered: bool, pressed: bool) -> Color32 {
    if !enabled {
        TEXT_MUTED
    } else {
        let c = btn_colors(kind);
        if hovered || pressed {
            c.fg_hover
        } else {
            c.fg
        }
    }
}

/// Standard-height (34 px) custom button. Pass `width` to force a width
/// (e.g. full-width CTAs in dialogs).
fn button_ex(
    ui: &mut Ui,
    label: &str,
    icon: Option<Icon>,
    kind: BtnKind,
    enabled: bool,
    width: Option<f32>,
) -> Response {
    let font = FontId::proportional(13.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE);
    let icon_sz = if icon.is_some() { 15.0 } else { 0.0 };
    let gap = if icon.is_some() && !label.is_empty() { 7.0 } else { 0.0 };
    let content_w = galley.size().x + icon_sz + gap;
    let height = 34.0;
    let natural_w = if label.is_empty() {
        height
    } else {
        (content_w + 24.0).max(36.0)
    };
    let wanted_w = match width {
        Some(w) => w.max(content_w + 20.0),
        None => natural_w,
    };
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(wanted_w, height), sense);
    if ui.is_rect_visible(rect) {
        let hovered = enabled && response.hovered();
        let pressed = enabled && response.is_pointer_button_down_on();
        let painter = ui.painter();
        paint_button_box(painter, rect, kind, enabled, hovered, pressed, 8.0);
        let fg = button_fg(kind, enabled, hovered, pressed);
        let mut x = rect.center().x - content_w / 2.0;
        if let Some(icon) = icon {
            let ir = Rect::from_center_size(
                pos2(x + icon_sz / 2.0, rect.center().y),
                vec2(icon_sz, icon_sz),
            );
            paint_icon(painter, icon, ir, fg);
            x += icon_sz + gap;
        }
        if !label.is_empty() {
            painter.text(
                pos2(x, rect.center().y),
                Align2::LEFT_CENTER,
                label,
                font,
                fg,
            );
        }
    }
    response
}

fn button(ui: &mut Ui, label: &str, icon: Option<Icon>, kind: BtnKind, enabled: bool) -> Response {
    button_ex(ui, label, icon, kind, enabled, None)
}

fn button_full(
    ui: &mut Ui,
    label: &str,
    icon: Option<Icon>,
    kind: BtnKind,
    enabled: bool,
    width: f32,
) -> Response {
    button_ex(ui, label, icon, kind, enabled, Some(width))
}

/// Square icon-only button (32 px by default).
fn icon_button(ui: &mut Ui, icon: Icon, size: f32, kind: BtnKind, enabled: bool) -> Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), sense);
    if ui.is_rect_visible(rect) {
        let hovered = enabled && response.hovered();
        let pressed = enabled && response.is_pointer_button_down_on();
        let painter = ui.painter();
        paint_button_box(painter, rect, kind, enabled, hovered, pressed, 8.0);
        let fg = button_fg(kind, enabled, hovered, pressed);
        let ir = Rect::from_center_size(rect.center(), vec2(size * 0.52, size * 0.52));
        paint_icon(painter, icon, ir, fg);
    }
    response
}

/// Circular transport button (primary = accent-filled play/pause).
fn circle_icon_button(
    ui: &mut Ui,
    icon: Icon,
    diameter: f32,
    primary: bool,
    enabled: bool,
) -> Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(diameter, diameter), sense);
    if ui.is_rect_visible(rect) {
        let hovered = enabled && response.hovered();
        let pressed = enabled && response.is_pointer_button_down_on();
        let painter = ui.painter();
        let center = rect.center();
        let radius = diameter * 0.5;
        let (fill, fg) = if !enabled {
            (SURFACE, TEXT_MUTED)
        } else if primary {
            let fill = if pressed {
                ACCENT_PRESSED
            } else if hovered {
                ACCENT_HOVER
            } else {
                ACCENT
            };
            (fill, Color32::WHITE)
        } else if pressed {
            (SURFACE_HOVER, Color32::WHITE)
        } else if hovered {
            (SURFACE_HOVER, Color32::WHITE)
        } else {
            (SURFACE_RAISED, TEXT_DIM)
        };
        painter.circle_filled(center, radius, fill);
        if !primary && enabled {
            painter.circle_stroke(center, radius - 0.5, Stroke::new(1.0_f32, BORDER));
        }
        let ir = Rect::from_center_size(center, vec2(diameter * 0.48, diameter * 0.48));
        paint_icon(painter, icon, ir, fg);
    }
    response
}

/// Pill-shaped toggle chip (library kind filters, scraper scope).
fn chip(ui: &mut Ui, label: &str, selected: bool, enabled: bool) -> Response {
    let font = FontId::proportional(12.5);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE);
    let height = 28.0;
    let width = (galley.size().x + 24.0).max(38.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), sense);
    if ui.is_rect_visible(rect) {
        let hovered = enabled && (response.hovered() || response.is_pointer_button_down_on());
        let pressed = enabled && response.is_pointer_button_down_on();
        let (fill, border, fg) = if !enabled {
            (SURFACE, BORDER, TEXT_MUTED)
        } else if selected {
            if pressed {
                (ACCENT_PRESSED, ACCENT_PRESSED, Color32::WHITE)
            } else if hovered {
                (ACCENT_HOVER, ACCENT_HOVER, Color32::WHITE)
            } else {
                (ACCENT, ACCENT, Color32::WHITE)
            }
        } else if pressed {
            (SURFACE_HOVER, BORDER_STRONG, TEXT)
        } else if hovered {
            (SURFACE_HOVER, BORDER_STRONG, TEXT)
        } else {
            (SURFACE, BORDER, TEXT_DIM)
        };
        let painter = ui.painter();
        let r = Rounding::same(height * 0.5);
        painter.rect_filled(rect, r, fill);
        painter.rect_stroke(rect, r, Stroke::new(1.0_f32, border));
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            font,
            fg,
        );
    }
    response
}

/// Small rounded text badge (item counts, format tags).
fn pill(ui: &mut Ui, text: &str, fill: Color32, fg: Color32, border: Option<Color32>) -> Response {
    let font = FontId::proportional(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE);
    let size = vec2(galley.size().x + 16.0, (galley.size().y + 6.0).max(22.0));
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let r = Rounding::same(size.y * 0.5);
        painter.rect_filled(rect, r, fill);
        if let Some(border) = border {
            painter.rect_stroke(rect, r, Stroke::new(1.0_f32, border));
        }
        painter.text(rect.center(), Align2::CENTER_CENTER, text, font, fg);
    }
    response
}

/// Custom checkbox row: rounded box + check glyph + label, whole row clickable.
fn checkbox(ui: &mut Ui, checked: &mut bool, label: &str) -> Response {
    let font = FontId::proportional(13.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE);
    let size = vec2(26.0 + galley.size().x, 26.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    if response.clicked() {
        *checked = !*checked;
    }
    if ui.is_rect_visible(rect) {
        let hovered = response.hovered();
        let painter = ui.painter();
        let box_rect = Rect::from_center_size(pos2(rect.min.x + 9.0, rect.center().y), vec2(18.0, 18.0));
        let r = Rounding::same(5.0);
        if *checked {
            let fill = if hovered { ACCENT_HOVER } else { ACCENT };
            painter.rect_filled(box_rect, r, fill);
            paint_icon(
                painter,
                Icon::Check,
                box_rect.shrink(3.0),
                Color32::WHITE,
            );
        } else {
            painter.rect_filled(box_rect, r, INPUT_BG);
            painter.rect_stroke(
                box_rect,
                r,
                Stroke::new(1.0_f32, if hovered { ACCENT } else { BORDER_STRONG }),
            );
        }
        let fg = if hovered { Color32::WHITE } else { TEXT };
        painter.text(
            pos2(box_rect.right() + 8.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            font,
            fg,
        );
    }
    response
}

/// Result of [`text_input`].
struct InputResponse {
    submitted: bool,
    clear_clicked: bool,
    changed: bool,
}

/// Styled single-line text field with optional leading icon and clear button.
/// `focus_request` focuses the field this frame (used by the `/` shortcut).
#[allow(clippy::too_many_arguments)]
fn text_input(
    ui: &mut Ui,
    id_salt: &str,
    value: &mut String,
    hint: &str,
    width: f32,
    leading: Option<Icon>,
    password: bool,
    clear: bool,
    focus_request: bool,
) -> InputResponse {
    let id = ui.make_persistent_id(("oxide-input", id_salt));
    let height = 34.0;
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let pointer_over = ui.rect_contains_pointer(rect);
    let leading_w = if leading.is_some() { 34.0 } else { 12.0 };
    let show_clear = clear && !value.is_empty();
    let trail_w = if show_clear { 30.0 } else { 10.0 };
    let edit_rect = Rect::from_min_max(
        pos2(rect.min.x + leading_w, rect.min.y + 4.0),
        pos2(rect.max.x - trail_w, rect.max.y - 4.0),
    );
    let edit_id = id.with("edit");
    // Background first (the TextEdit is frameless and painted after).
    let bg = if ui.memory(|m| m.has_focus(edit_id)) {
        Color32::from_rgb(17, 20, 31)
    } else if pointer_over {
        Color32::from_rgb(18, 21, 32)
    } else {
        INPUT_BG
    };
    let rounding = Rounding::same(9.0);
    ui.painter().rect_filled(rect, rounding, bg);
    let hint_text = RichText::new(hint).color(TEXT_MUTED);
    let mut edit = egui::TextEdit::singleline(value)
        .id(edit_id)
        .frame(false)
        .margin(Margin::symmetric(0.0, 4.0))
        .text_color(TEXT)
        .desired_width(edit_rect.width())
        .hint_text(hint_text);
    if password {
        edit = edit.password(true);
    }
    let response = ui.put(edit_rect, edit);
    if focus_request {
        response.request_focus();
    }
    let changed = response.changed();
    let focused = response.has_focus();
    let submitted = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    let border = if focused {
        ACCENT
    } else if pointer_over {
        BORDER_STRONG
    } else {
        BORDER
    };
    ui.painter().rect_stroke(
        rect,
        rounding,
        Stroke::new(if focused { 1.5_f32 } else { 1.0_f32 }, border),
    );
    if let Some(icon) = leading {
        let ir = Rect::from_center_size(
            pos2(rect.min.x + 19.0, rect.center().y),
            vec2(15.0, 15.0),
        );
        paint_icon(
            ui.painter(),
            icon,
            ir,
            if focused { ACCENT_LIGHT } else { TEXT_MUTED },
        );
    }
    let mut clear_clicked = false;
    if show_clear {
        let clear_rect =
            Rect::from_center_size(pos2(rect.max.x - 18.0, rect.center().y), vec2(24.0, 24.0));
        let cresp = ui.interact(clear_rect, id.with("clear"), Sense::click());
        let hovered = cresp.hovered();
        if hovered {
            ui.painter().circle_filled(
                clear_rect.center(),
                10.0,
                Color32::from_white_alpha(18),
            );
        }
        paint_icon(
            ui.painter(),
            Icon::Close,
            clear_rect.shrink(6.5),
            if hovered { Color32::WHITE } else { TEXT_MUTED },
        );
        clear_clicked = cresp.clicked();
    }
    InputResponse {
        submitted,
        clear_clicked,
        changed,
    }
}

/// Result of [`slider_widget`].
struct SliderResult {
    response: Response,
    changed: bool,
    /// Pointer is down on the slider this frame.
    dragging: bool,
    /// Pointer interaction ended this frame (click or drag release).
    released: bool,
}

/// Custom rounded slider with hover time tooltip (timeline) or compact form
/// (volume). Returns the interaction state needed by the scrub state machine.
#[allow(clippy::too_many_arguments)]
fn slider_widget(
    ui: &mut Ui,
    value: &mut f64,
    min: f64,
    max: f64,
    width: f32,
    enabled: bool,
    accent: Color32,
    show_tooltip: bool,
) -> SliderResult {
    let height = if show_tooltip { 30.0 } else { 24.0 };
    let sense = if enabled {
        Sense::click_and_drag()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), sense);
    let span = (max - min).max(f64::EPSILON);
    let pad = 7.0;
    let track_x0 = rect.left() + pad;
    let track_x1 = (rect.right() - pad).max(track_x0 + 1.0);
    let track_y = if show_tooltip {
        rect.center().y + 4.0
    } else {
        rect.center().y
    };
    let pointer_pos = ui.input(|i| i.pointer.interact_pos());
    let mut changed = false;
    let mut dragging = false;
    let mut released = false;
    let update_from_pos = |value: &mut f64, pos: Pos2| -> bool {
        let t = ((pos.x - track_x0) / (track_x1 - track_x0)).clamp(0.0, 1.0) as f64;
        let new_v = (min + t * span).clamp(min, max);
        let eps = (span * 1e-6).max(1e-9);
        if (new_v - *value).abs() > eps {
            *value = new_v;
            true
        } else {
            false
        }
    };
    if enabled {
        let down = response.is_pointer_button_down_on() || response.dragged();
        if down {
            if let Some(pos) = pointer_pos {
                if update_from_pos(value, pos) {
                    changed = true;
                }
                dragging = true;
                if !response.has_focus() {
                    response.request_focus();
                }
            }
        }
        if response.clicked() || response.drag_stopped() {
            if let Some(pos) = pointer_pos {
                let _ = update_from_pos(value, pos);
            }
            changed = true;
            released = true;
        }
        if response.has_focus() {
            let step = if span > 10.0 {
                1.0
            } else {
                (span * 0.05).max(0.01)
            };
            let mut delta = 0.0;
            if ui.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
                delta -= step;
            }
            if ui.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
                delta += step;
            }
            if delta != 0.0 {
                let new_v = (*value + delta).clamp(min, max);
                if new_v != *value {
                    *value = new_v;
                    changed = true;
                }
            }
        }
    }
    if ui.is_rect_visible(rect) {
        let hovered = enabled && (response.hovered() || dragging);
        let frac = ((*value - min) / span).clamp(0.0, 1.0) as f32;
        let painter = ui.painter();
        let track_h = 4.0;
        let track_rect = Rect::from_min_max(
            pos2(track_x0, track_y - track_h / 2.0),
            pos2(track_x1, track_y + track_h / 2.0),
        );
        let r = Rounding::same(track_h / 2.0);
        painter.rect_filled(
            track_rect,
            r,
            if enabled {
                Color32::from_rgb(45, 51, 71)
            } else {
                SURFACE_RAISED
            },
        );
        let fill_w = (track_x1 - track_x0) * frac;
        if fill_w > 0.5 {
            let fill_rect = Rect::from_min_max(
                track_rect.min,
                pos2(track_x0 + fill_w, track_rect.max.y),
            );
            painter.rect_filled(
                fill_rect,
                r,
                if enabled { accent } else { TEXT_MUTED },
            );
        }
        let thumb_x = track_x0 + fill_w;
        let thumb_r = if !enabled {
            4.0
        } else if dragging || hovered {
            6.5
        } else {
            5.0
        };
        if enabled && (dragging || hovered) {
            painter.circle_filled(
                pos2(thumb_x, track_y),
                thumb_r + 4.5,
                Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 48),
            );
        }
        painter.circle_filled(
            pos2(thumb_x, track_y),
            thumb_r,
            if enabled { Color32::WHITE } else { TEXT_MUTED },
        );
        if show_tooltip && enabled && hovered {
            if let Some(pos) = pointer_pos {
                let t = ((pos.x - track_x0) / (track_x1 - track_x0)).clamp(0.0, 1.0) as f64;
                let hover_v = min + t * span;
                let text = fmt_secs(hover_v);
                let font = FontId::monospace(10.5);
                let galley = painter.layout_no_wrap(text, font, Color32::WHITE);
                let size = galley.size() + vec2(12.0, 5.0);
                let cx = pos.x.clamp(rect.left() + size.x / 2.0, rect.right() - size.x / 2.0);
                let bg = Rect::from_center_size(pos2(cx, rect.top() + size.y / 2.0), size);
                painter.rect_filled(bg, Rounding::same(5.0), Color32::from_rgb(32, 37, 54));
                painter.rect_stroke(
                    bg,
                    Rounding::same(5.0),
                    Stroke::new(1.0_f32, BORDER_STRONG),
                );
                painter.galley(bg.min + vec2(6.0, 2.5), galley, Color32::WHITE);
            }
        }
    }
    SliderResult {
        response,
        changed,
        dragging,
        released,
    }
}

/// Rounded progress bar (scraper progress, audio progress).
fn progress_bar(ui: &mut Ui, frac: f32, width: f32, height: f32, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    if ui.is_rect_visible(rect) {
        let r = Rounding::same(height * 0.5);
        let painter = ui.painter();
        painter.rect_filled(rect, r, Color32::from_rgb(34, 39, 56));
        let f = frac.clamp(0.0, 1.0);
        if f > 0.0 {
            let w = (rect.width() * f).max(height).min(rect.width());
            painter.rect_filled(
                Rect::from_min_size(rect.min, vec2(w, height)),
                r,
                color,
            );
        }
    }
    response
}

/// Rounded inset section card with a hairline border.
fn section_card(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    egui::Frame::none()
        .fill(Color32::from_rgb(17, 20, 30))
        .stroke(Stroke::new(1.0_f32, BORDER))
        .rounding(Rounding::same(10.0))
        .inner_margin(Margin::same(12.0))
        .show(ui, |ui| {
            let w = ui.available_width();
            ui.set_width(w);
            add_contents(ui);
        });
}

/// Paint a poster/cover texture (or colour placeholder) into `rect` with
/// rounded corners, cropping to fill the rect (centre-cropped, no distortion).
fn paint_cover(
    painter: &egui::Painter,
    rect: Rect,
    texture: Option<&egui::TextureHandle>,
    rounding: Rounding,
    fallback: Color32,
) {
    match texture {
        Some(tex) => {
            let [iw, ih] = tex.size();
            let (iw, ih) = (iw.max(1) as f32, ih.max(1) as f32);
            let tex_aspect = iw / ih;
            let rect_aspect = rect.width() / rect.height().max(1.0);
            let uv = if tex_aspect > rect_aspect {
                let frac = rect_aspect / tex_aspect;
                let x0 = (1.0 - frac) * 0.5;
                Rect::from_min_max(pos2(x0, 0.0), pos2(x0 + frac, 1.0))
            } else {
                let frac = tex_aspect / rect_aspect;
                let y0 = (1.0 - frac) * 0.5;
                Rect::from_min_max(pos2(0.0, y0), pos2(1.0, y0 + frac))
            };
            painter.add(egui::epaint::RectShape {
                rect,
                rounding,
                fill: Color32::WHITE,
                stroke: Stroke::NONE,
                blur_width: 0.0,
                fill_texture_id: tex.id(),
                uv,
            });
        }
        None => {
            painter.rect_filled(rect, rounding, fallback);
        }
    }
}

/// Library setting key under which the TMDB API key is stored.
const TMDB_KEY_SETTING: &str = "tmdb_api_key";

/// One item update from the background scrape worker.
enum ScrapeEvent {
    /// The worker started on an entry (`index` is 1-based).
    Started { index: usize, title: String },
    /// An entry was scraped and is ready to be stored.
    Done {
        entry: Box<MediaEntry>,
        warnings: Vec<String>,
    },
    /// An entry could not be scraped.
    Failed { title: String, error: String },
}

/// A scrape run in progress (worker thread + progress counters).
struct ScrapeJob {
    rx: Receiver<ScrapeEvent>,
    total: usize,
    finished: usize,
    ok: usize,
    failed: usize,
    /// "index/total — title" of the entry being worked on.
    current: String,
    cancel: Arc<AtomicBool>,
}

/// One progress/finish update from the background scan worker.
enum ScanEvent {
    /// The worker is about to probe `path`.
    Progress(PathBuf),
    /// The scan finished (or could not start) with this report.
    Done(Result<ScanReport, String>),
}

/// Which folders a background scan covers.
enum ScanKind {
    /// One folder picked by the user (also registers it for rescans).
    Folder(PathBuf),
    /// Every registered folder (the Rescan button).
    RescanAll(Vec<PathBuf>),
}

/// A folder scan/rescan running on a background thread (probing files with
/// ffprobe one by one used to freeze the UI for the whole scan).
struct ScanJob {
    rx: Receiver<ScanEvent>,
    cancel: Arc<AtomicBool>,
    /// What is being scanned, for status text ("Scanning Films…").
    label: String,
    /// Path currently being probed.
    current: String,
    found: usize,
}

/// What the "are you sure?" window is asking to remove.
#[derive(Clone)]
enum ConfirmRemove {
    /// A registered folder and all its library entries.
    Folder(PathBuf),
    /// A single library entry (the media file itself is untouched).
    Entry(PathBuf),
}

/// Action chosen from a library card's right-click menu.
enum CardAction {
    Play(PathBuf),
    /// Insert after the current queue item (or at front if nothing playing).
    QueueNext(PathBuf),
    /// Append to the end of the queue.
    QueueLast(PathBuf),
    Scrape(MediaEntry),
    Remove(PathBuf),
    Reveal(PathBuf),
    CopyPath(PathBuf),
    /// Set (true) or clear (false) the watched mark for a path.
    SetWatched(PathBuf, bool),
}

/// A gapless audio successor queued in the current `AudioPlayer` (see
/// `try_start_gapless`): the queue slot it belongs to and the probed
/// metadata the UI swaps to when the transition fires.
struct GaplessPending {
    target_pos: usize,
    info: MediaInfo,
    resume: Option<f64>,
}

/// Library card ordering (header dropdown).
#[derive(Default, Clone, Copy, PartialEq)]
enum SortBy {
    #[default]
    Title,
    Year,
    Rating,
    Runtime,
    /// Recently added (newest first).
    DateAdded,
}

impl SortBy {
    fn label(self) -> &'static str {
        match self {
            SortBy::Title => "Title",
            SortBy::Year => "Year (newest)",
            SortBy::Rating => "Rating",
            SortBy::Runtime => "Runtime (longest)",
            SortBy::DateAdded => "Date Added (newest)",
        }
    }
}

/// Which surface the central panel is showing.
#[derive(Default, Clone, Copy)]
enum Surface {
    #[default]
    Idle,
    Video,
    Audio,
}

/// Repeat behaviour at the end of a track / the queue.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl RepeatMode {
    /// Next mode when the Repeat button is clicked (Off → All → One → Off).
    fn next(self) -> Self {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        }
    }

    fn label(self) -> &'static str {
        match self {
            RepeatMode::Off => "Repeat off",
            RepeatMode::All => "Repeat all",
            RepeatMode::One => "Repeat one",
        }
    }
}

/// Saved pre-shuffle queue so turning shuffle off restores the original
/// order. `map[new_pos]` is the index that item had in `before`.
struct ShuffleState {
    before: Vec<PathBuf>,
    map: Vec<usize>,
}

/// Result of stepping through the queue while skipping unplayable files.
enum QueueStep {
    /// A queued item opened.
    Started,
    /// There was no further item in that direction.
    EndOfQueue,
    /// Items were tried but none could be opened; carries the last error.
    Failed(String),
}

/// Top-level app state.
struct App {
    /// Path typed into the address field (and what "Open" acts on).
    path_input: String,
    /// Last status / error message, shown in the top bar.
    status: String,
    /// What the central panel currently shows.
    surface: Surface,
    /// Probed metadata for the open file.
    info: Option<MediaInfo>,
    /// The live sidecar decoder (None when nothing is playing or audio-only).
    decoder: Option<VideoDecoder>,
    /// The live audio player (None when the file has no audio).
    audio: Option<AudioPlayer>,
    /// The GPU texture the decoded frames are uploaded into.
    texture: Option<egui::TextureHandle>,
    /// Playback state.
    playing: bool,
    /// Wall-clock anchor for the playback timeline (None while paused/stopped).
    clock: Option<Instant>,
    /// Seconds of playback accumulated before the current play segment.
    paused_at: f64,
    /// Absolute playback offset where the current decoder session started:
    /// `0.0` on open, the seek target after a seek. Frame pacing counts from
    /// here so a seeked decoder (whose frame counter restarts at 0) still plays
    /// in real time.
    anchor: f64,
    /// Number of frames consumed so far (drives catch-up pacing).
    shown: u64,
    /// Duration of one frame at the file's native rate.
    frame_dur: Duration,
    /// True once the decoder hit EOF (or was stopped).
    ended: bool,
    /// Output volume (0.0..=1.0), kept across files.
    volume: f32,
    /// Mute toggle (M key / volume icon): silences output without losing
    /// the chosen volume level.
    muted: bool,
    /// Volume to restore on unmute.
    volume_before_mute: f32,
    /// SQLite library handle (None if the database could not be opened).
    library: Option<Library>,
    /// Path of the library database file. Background scan workers open their
    /// own connection here (see `start_scan`) instead of sharing this handle.
    library_path: PathBuf,
    /// Background folder scan/rescan, if one is running.
    scan_job: Option<ScanJob>,
    /// Most recent egui context (scan starts happen from helpers that do not
    /// receive one; the worker uses it to wake the UI between files).
    last_ctx: egui::Context,
    /// Seek-slider scrub position while dragging/keyboard-adjusting it
    /// (the slider shows this instead of the advancing playback position,
    /// which otherwise fights the pointer mid-drag).
    scrub_pos: Option<f64>,
    /// Set by the `/` shortcut: focus the library search box next frame.
    search_focus_pending: bool,
    /// Removal awaiting confirmation in a small dialog (folder / entry).
    confirm_remove: Option<ConfirmRemove>,
    /// Window title last sent to the viewport (sends only on change).
    window_title: String,
    /// Bumped whenever `entries` is reloaded; invalidates the cached sort
    /// order and search index so library frames don't re-sort/re-scan every
    /// entry on every repaint.
    library_version: u64,
    /// Cached [`sorted_order`] result for (`library_version`, sort key).
    order_cache: Vec<usize>,
    order_cache_version: u64,
    order_cache_sort: SortBy,
    /// Lower-cased "title + genres + year" haystack per entry (parallel to
    /// `entries`), rebuilt alongside the sort cache.
    search_index: Vec<String>,
    /// Library entries shown in the browser (sorted by title).
    entries: Vec<MediaEntry>,
    /// Folders registered for scanning (persisted in the library DB).
    folders: Vec<PathBuf>,
    /// Library search filter text.
    search: String,
    /// Library card ordering.
    sort_by: SortBy,
    /// Library kind filter (`None` = all kinds).
    kind_filter: Option<MediaKind>,
    /// Continue Watching filter: show only entries with a saved resume
    /// position well inside the runtime (orthogonal to the kind chips).
    continue_only: bool,
    /// First click of a possible double-click on the video picture,
    /// awaiting the second: single click = pause (after the 250 ms
    /// disambiguation delay), double click = fullscreen.
    pending_click_at: Option<Instant>,
    /// Last pointer movement (fullscreen bar/cursor auto-hide).
    last_activity: Instant,
    /// Last seen pointer position (movement detection).
    last_pointer_pos: Option<egui::Pos2>,
    /// Whether the registered-folders panel is expanded in the library header.
    show_folders: bool,
    /// Whether the viewport is in fullscreen (video playback only).
    fullscreen: bool,
    /// Subtitle sidecars discovered next to the open file (best match first).
    sub_tracks: Vec<SubtitleTrack>,
    /// Selected subtitle: 0 = off, otherwise index into `sub_tracks` + 1.
    sub_selected: usize,
    /// Parsed cues of the selected track (empty when off/unavailable).
    sub_cues: Vec<Cue>,
    /// Subtitle timing offset in seconds (positive = cues appear later).
    sub_delay_secs: f64,
    /// Audio timing offset in seconds (positive = audio plays later than
    /// video; applied as a seek offset when opening/resuming audio).
    audio_delay_secs: f64,
    /// Selected audio track: index into `MediaInfo::audio_tracks` (0 = first).
    audio_track_sel: usize,
    /// Playback queue: the visible library cards in display order when a card
    /// is clicked, or the files dropped together, or just the single opened
    /// file. Next/Previous and auto-advance walk this list.
    queue: Vec<PathBuf>,
    /// Index of the item in `queue` currently loaded.
    queue_pos: usize,
    /// Playback rate (1.0 = normal), cycled through [`SPEED_PRESETS`] by the
    /// transport-bar speed button and persisted across sessions.
    speed: f64,
    /// Repeat mode (transport-bar toggle; cycles Off → All → One).
    repeat_mode: RepeatMode,
    /// Whether the queue plays in shuffled order. The flag applies to
    /// queues built while it is on; [`App::stop_from_user`] keeps the flag
    /// but drops the saved unshuffle state along with the queue.
    shuffle: bool,
    /// Original queue + index map while `shuffle` has reordered `queue`.
    shuffle_state: Option<ShuffleState>,
    /// Gapless audio successor queued in the audio player, awaiting the
    /// current source's exhaustion (audio-only playback only).
    gapless_pending: Option<GaplessPending>,
    /// Whether a gapless preload was already attempted for the current
    /// item (success sets `gapless_pending`; failure shouldn't retry
    /// probing every frame until the item changes).
    gapless_attempted: bool,
    /// Last time playback progress was written to the library settings.
    last_progress_save: Instant,
    /// Poster file resolved for each media path (`None` = folder has no art).
    /// Resolved lazily in the background on first display and cached for the
    /// session.
    poster_paths: HashMap<PathBuf, Option<PathBuf>>,
    /// Decoded poster textures, keyed by media path (LRU-evicted, bounded).
    poster_textures: HashMap<PathBuf, egui::TextureHandle>,
    /// Last library frame each poster texture was painted on (for eviction).
    poster_last_used: HashMap<PathBuf, u64>,
    /// Monotonic counter bumped once per library frame (LRU clock).
    poster_frame: u64,
    /// Background poster resolver/decoder (also fills the on-disk thumbnail
    /// cache). Spawned lazily when the library first needs a poster.
    poster_worker: Option<PosterWorker>,
    /// Media paths with a poster request currently queued or being decoded.
    poster_pending: HashSet<PathBuf>,
    /// Bumped on every library refresh; results from older generations are
    /// ignored so stale artwork can never attach to a reloaded entry.
    poster_generation: u64,
    /// Directory for the persistent cover-thumbnail cache.
    poster_cache_dir: PathBuf,
    /// Whether the "Scraper — TMDB" window is open.
    scrape_open: bool,
    /// TMDB API key text field (prefilled from the library setting or
    /// `TMDB_API_KEY`; saved back into the library settings table).
    scrape_key: String,
    /// Scraper options: write a missing `<stem>.nfo`.
    scrape_nfo: bool,
    /// Scraper options: download a missing poster.
    scrape_poster: bool,
    /// Scraper options: download missing fanart.
    scrape_fanart: bool,
    /// Scraper scope: skip entries that already have a poster or an NFO.
    scrape_missing_only: bool,
    /// Cached `(library_version, count)` for the "Only missing poster/NFO"
    /// scope, so sidecar lookups happen once instead of on every repaint.
    scrape_missing_cache: Option<(u64, usize)>,
    /// Background scrape run, if one is in progress.
    scrape_job: Option<ScrapeJob>,
    /// Status line of the most recent finished scrape run.
    scrape_summary: String,
    /// Per-entry problems from the most recent run (title, message).
    scrape_failures: Vec<(String, String)>,
}

impl Default for App {
    fn default() -> Self {
        #[cfg(test)]
        let library_path = PathBuf::from(":memory:");
        #[cfg(not(test))]
        let library_path = library_db_path();
        let mut app = Self {
            path_input: String::new(),
            status: String::new(),
            surface: Surface::Idle,
            info: None,
            decoder: None,
            audio: None,
            texture: None,
            playing: false,
            clock: None,
            paused_at: 0.0,
            anchor: 0.0,
            shown: 0,
            frame_dur: Duration::ZERO,
            ended: false,
            volume: 1.0,
            muted: false,
            volume_before_mute: 1.0,
            library: None,
            library_path,
            scan_job: None,
            last_ctx: egui::Context::default(),
            scrub_pos: None,
            search_focus_pending: false,
            confirm_remove: None,
            window_title: String::new(),
            library_version: 0,
            order_cache: Vec::new(),
            order_cache_version: u64::MAX,
            order_cache_sort: SortBy::Title,
            search_index: Vec::new(),
            entries: Vec::new(),
            folders: Vec::new(),
            search: String::new(),
            sort_by: SortBy::Title,
            kind_filter: None,
            continue_only: false,
            pending_click_at: None,
            last_activity: Instant::now(),
            last_pointer_pos: None,
            show_folders: false,
            fullscreen: false,
            sub_tracks: Vec::new(),
            sub_selected: 0,
            sub_cues: Vec::new(),
            sub_delay_secs: 0.0,
            audio_delay_secs: 0.0,
            audio_track_sel: 0,
            queue: Vec::new(),
            queue_pos: 0,
            speed: 1.0,
            repeat_mode: RepeatMode::Off,
            shuffle: false,
            shuffle_state: None,
            gapless_pending: None,
            gapless_attempted: false,
            last_progress_save: Instant::now(),
            poster_paths: HashMap::new(),
            poster_textures: HashMap::new(),
            poster_last_used: HashMap::new(),
            poster_frame: 0,
            poster_worker: None,
            poster_pending: HashSet::new(),
            poster_generation: 0,
            poster_cache_dir: poster_cache_dir(),
            scrape_open: false,
            scrape_key: String::new(),
            scrape_nfo: true,
            scrape_poster: true,
            scrape_fanart: true,
            scrape_missing_only: false,
            scrape_missing_cache: None,
            scrape_job: None,
            scrape_summary: String::new(),
            scrape_failures: Vec::new(),
        };
        // Unit tests must never read or write the real user database.
        #[cfg(test)]
        let opened = Library::open_in_memory();
        #[cfg(not(test))]
        let opened = Library::open(&app.library_path.clone());
        match opened {
            Ok(lib) => {
                // Prefill the scraper key: saved setting first, then env.
                app.scrape_key = lib
                    .setting(TMDB_KEY_SETTING)
                    .ok()
                    .flatten()
                    .or_else(|| std::env::var("TMDB_API_KEY").ok())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                // Restore the persisted volume level from last session.
                if let Ok(Some(saved)) = lib.setting("volume") {
                    if let Ok(v) = saved.trim().parse::<f32>() {
                        app.volume = v.clamp(0.0, 1.0);
                    }
                }
                // Restore the persisted playback speed (sanitised like the
                // core sidecars: finite, clamped to 0.25×–4×).
                if let Ok(Some(saved)) = lib.setting("speed") {
                    if let Ok(v) = saved.trim().parse::<f64>() {
                        if v.is_finite() && v > 0.0 {
                            app.speed = v.clamp(0.25, 4.0);
                        }
                    }
                }
                app.library = Some(lib);
                app.refresh_library();
            }
            Err(e) => app.status = format!("Library unavailable: {e}"),
        }
        app
    }
}

/// Where the library database lives: `%APPDATA%\Oxide\library.db`, falling
/// back to the temp directory when `APPDATA` is unset. Unit tests use an
/// in-memory database (see `Default`) and never touch this path.
#[cfg(not(test))]
fn library_db_path() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Oxide")
        .join("library.db")
}

impl App {
    /// Reload entries and folders from the library database.
    fn refresh_library(&mut self) {
        // Artwork may have appeared/changed on disk since the last scan:
        // drop cached poster paths + textures and re-resolve lazily.
        self.poster_paths.clear();
        self.poster_textures.clear();
        self.poster_last_used.clear();
        self.poster_pending.clear();
        self.poster_generation = self.poster_generation.wrapping_add(1);
        self.scrape_missing_cache = None;
        if let Some(worker) = &self.poster_worker {
            worker.reset();
        }
        let Some(lib) = &self.library else {
            self.entries.clear();
            self.folders.clear();
            self.search_index.clear();
            self.library_version = self.library_version.wrapping_add(1);
            return;
        };
        self.entries = lib.all().unwrap_or_default();
        self.folders = lib.folders().unwrap_or_default();
        // Rebuild the lowercase search haystacks once per reload instead of
        // lowercasing every title/genre on every repaint while filtering.
        self.search_index = self.entries.iter().map(search_haystack).collect();
        self.library_version = self.library_version.wrapping_add(1);
    }

    /// Display order for `entries` under the current sort, reusing the
    /// cached permutation when neither the library nor the sort key changed
    /// (sorting thousands of entries on every mouse-move repaint was a
    /// visible source of library scroll jank).
    fn display_order(&mut self) -> &[usize] {
        if self.order_cache_version != self.library_version
            || self.order_cache_sort != self.sort_by
            || self.order_cache.len() != self.entries.len()
        {
            self.order_cache = sorted_order(&self.entries, self.sort_by);
            self.order_cache_version = self.library_version;
            self.order_cache_sort = self.sort_by;
        }
        &self.order_cache
    }

    /// Whether entry `idx` passes the current search needle + kind filter.
    /// Uses the precomputed lowercase haystacks when they match `entries`
    /// (the normal case after a library reload); falls back to the entry's
    /// own matcher for entries assigned directly (tests).
    fn entry_visible(
        &self,
        idx: usize,
        needle: &str,
        kind_filter: Option<MediaKind>,
        continue_only: bool,
    ) -> bool {
        let Some(entry) = self.entries.get(idx) else {
            return false;
        };
        if let Some(kind) = kind_filter {
            if entry.kind != kind {
                return false;
            }
        }
        if continue_only && !in_progress(entry) {
            return false;
        }
        if needle.is_empty() {
            return true;
        }
        if self.search_index.len() == self.entries.len() {
            self.search_index[idx].contains(needle)
        } else {
            entry.matches(needle)
        }
    }

    /// "Browse…" file picker shared by the top bar and the empty-library
    /// screen: pick a media file and play it.
    fn pick_and_open_file(&mut self, ctx: &egui::Context) {
        // Single source of truth: the core scanner's extension lists, so
        // the picker can never drift from what a folder scan accepts
        // (it previously omitted e.g. ogv/vob that scans happily ingest).
        let mut exts: Vec<&str> = library::VIDEO_EXTS.to_vec();
        exts.extend_from_slice(library::AUDIO_EXTS);
        if let Some(file) = rfd::FileDialog::new()
            .add_filter("Media", &exts)
            .add_filter("Playlists", &["m3u", "m3u8"])
            .pick_file()
        {
            self.path_input = file.to_string_lossy().into_owned();
            self.open(ctx, &file);
        }
    }

    /// Pick a folder and scan its media files into the library.
    fn scan_folder_dialog(&mut self) {
        let Some(folder) = rfd::FileDialog::new()
            .set_title("Choose a media folder to scan")
            .pick_folder()
        else {
            return;
        };
        self.scan_folder(&folder);
    }

    /// Scan one folder into the library and register it for future rescans.
    /// Scanning additional folders (other drives/locations) is additive:
    /// existing entries and folders are kept. The probe-heavy work runs on a
    /// background thread (see [`App::start_scan`]); this used to run inline
    /// and freeze the whole window for the duration of a large scan.
    fn scan_folder(&mut self, folder: &Path) {
        let name = folder
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| folder.display().to_string());
        self.start_scan(ScanKind::Folder(folder.to_path_buf()), format!("Scanning {name}…"));
    }

    /// Start a background scan. `kind` selects one folder vs. every
    /// registered folder; the worker opens its own database connection
    /// (the UI handle stays on this thread, like the scraper worker) and
    /// reports the file it is probing so the UI can show progress.
    fn start_scan(&mut self, kind: ScanKind, label: String) {
        if self.scan_job.is_some() {
            self.status = "A scan is already running.".into();
            return;
        }
        if self.scrape_job.is_some() {
            self.status = "Wait for the scrape to finish (or press Stop) before scanning.".into();
            return;
        }
        if self.library.is_none() {
            self.status = "Library database unavailable".into();
            return;
        }
        let Some(bin) = decode::resolve() else {
            self.status = "FFmpeg not found — needed to probe files while scanning".into();
            return;
        };
        if bin.ffprobe.is_none() {
            // Without ffprobe every probed file would fail identically;
            // say so up front instead of scanning to an all-errors report.
            self.status =
                "FFmpeg found without ffprobe — scanning needs ffprobe next to ffmpeg".into();
            return;
        }
        let ctx = self.last_ctx.clone();
        self.spawn_scan(kind, bin, label, &ctx);
    }

    /// Spawn the scan worker thread and register the job.
    fn spawn_scan(&mut self, kind: ScanKind, bin: decode::FFmpegBin, label: String, ctx: &egui::Context) {
        let (tx, rx) = std::sync::mpsc::channel::<ScanEvent>();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let db_path = self.library_path.clone();
        let worker_ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<ScanReport, String> {
                let mut lib = Library::open(&db_path)
                    .map_err(|e| format!("opening library database: {e}"))?;
                let mut progress = |path: &Path| {
                    let _ = tx.send(ScanEvent::Progress(path.to_path_buf()));
                    worker_ctx.request_repaint();
                };
                let report = match &kind {
                    ScanKind::Folder(root) => {
                        let r = library::scan_into_with_progress(
                            &mut lib, root, &bin, &mut progress, &worker_cancel,
                        );
                        // Register the folder even when cancelled: the
                        // entries probed so far are in the library, and a
                        // later rescan should cover the rest of the tree.
                        let _ = lib.add_folder(root);
                        r
                    }
                    ScanKind::RescanAll(folders) => library::rescan_all_with_progress(
                        &mut lib, folders, &bin, &mut progress, &worker_cancel,
                    ),
                };
                Ok(report)
            })();
            let _ = tx.send(ScanEvent::Done(result));
            worker_ctx.request_repaint();
        });
        self.status = label.clone();
        self.scan_job = Some(ScanJob {
            rx,
            cancel,
            label,
            current: String::new(),
            found: 0,
        });
    }

    /// Apply scan-worker events; on completion refresh the library from the
    /// UI-owned connection (the worker's writes are committed per file).
    fn step_scan(&mut self) {
        let Some(job) = self.scan_job.as_mut() else {
            return;
        };
        let mut done: Option<Result<ScanReport, String>> = None;
        loop {
            match job.rx.try_recv() {
                Ok(ScanEvent::Progress(path)) => {
                    job.found += 1;
                    job.current = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                }
                Ok(ScanEvent::Done(result)) => {
                    done = Some(result);
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    done = Some(Err("scan worker stopped unexpectedly".into()));
                    break;
                }
            }
        }
        if let Some(result) = done {
            let Some(job) = self.scan_job.take() else {
                return;
            };
            self.refresh_library();
            self.status = match result {
                Ok(report) => {
                    let prefix = if report.cancelled {
                        "Scan stopped".to_string()
                    } else {
                        job.label.replace('…', "")
                    };
                    format!("{prefix}: {}", report.summary())
                }
                Err(e) => format!("Scan failed: {e}"),
            };
        }
    }

    /// Remove a registered folder and its library entries.
    fn remove_folder(&mut self, folder: &Path) {
        let Some(lib) = self.library.as_mut() else {
            self.status = "Library database unavailable".into();
            return;
        };
        match lib.remove_folder(folder) {
            Ok(removed) => {
                self.refresh_library();
                self.status = format!(
                    "Removed {} ({removed} entr{} removed).",
                    folder.display(),
                    if removed == 1 { "y" } else { "ies" }
                );
            }
            Err(e) => self.status = format!("Could not remove folder: {e}"),
        }
    }

    /// Rescan every registered folder (background thread, see
    /// [`App::start_scan`]), dropping entries whose file vanished.
    fn rescan_library(&mut self) {
        if self.scan_job.is_some() {
            self.status = "A scan is already running.".into();
            return;
        }
        let Some(folders) = self.library.as_ref().map(|lib| lib.folders().unwrap_or_default())
        else {
            self.status = "Library database unavailable".into();
            return;
        };
        if folders.is_empty() {
            self.status = "No scanned folders yet — use “Scan folder…” first".into();
            return;
        }
        self.start_scan(ScanKind::RescanAll(folders), "Rescanning library…".into());
    }

    /// The TMDB API key to use: the text field when non-empty, else the
    /// `TMDB_API_KEY` environment variable.
    fn tmdb_key(&self) -> String {
        let typed = self.scrape_key.trim();
        if !typed.is_empty() {
            typed.to_string()
        } else {
            nonempty_env("TMDB_API_KEY").unwrap_or_default()
        }
    }

    /// Entries a scrape run with the given scope would process.
    fn scrape_candidates(&self, missing_only: bool) -> Vec<MediaEntry> {
        let mut out: Vec<MediaEntry> = self
            .entries
            .iter()
            .filter(|e| e.kind == MediaKind::Movie)
            .filter(|e| {
                !missing_only
                    || library::find_poster(&e.path).is_none()
                    || library::find_nfo(&e.path).is_none()
            })
            .cloned()
            .collect();
        out.sort_by_key(|e| e.title.to_lowercase());
        out
    }

    /// Number of entries a scrape run would process (no cloning — used for
    /// the live button label in the scraper window). The "missing poster/NFO"
    /// result is cached per library version because probing every movie's
    /// sidecars is far too slow to repeat on every repaint on an HDD.
    fn scrape_candidate_count(&mut self, missing_only: bool) -> usize {
        if !missing_only {
            return self
                .entries
                .iter()
                .filter(|e| e.kind == MediaKind::Movie)
                .count();
        }
        if let Some((version, count)) = self.scrape_missing_cache {
            if version == self.library_version {
                return count;
            }
        }
        let count = self
            .entries
            .iter()
            .filter(|e| e.kind == MediaKind::Movie)
            .filter(|e| {
                library::find_poster(&e.path).is_none()
                    || library::find_nfo(&e.path).is_none()
            })
            .count();
        self.scrape_missing_cache = Some((self.library_version, count));
        count
    }

    /// Start scraping `entries` on a background thread. Progress and results
    /// arrive as [`ScrapeEvent`]s; [`App::step_scraper`] applies them on the
    /// UI thread (TMDB is slow, the UI must stay responsive).
    fn start_scrape(&mut self, entries: Vec<MediaEntry>, ctx: &egui::Context) {
        if self.scan_job.is_some() {
            // A scan probes the same sidecar files the scraper writes.
            self.scrape_open = true;
            self.status = "Wait for the scan to finish before scraping.".into();
            return;
        }
        if self.scrape_job.is_some() {
            self.status = "A scrape is already running — wait for it or press Stop.".into();
            return;
        }
        let key = self.tmdb_key();
        if key.is_empty() {
            self.scrape_open = true;
            self.status =
                "TMDB API key missing — paste one in Scrape… or set TMDB_API_KEY.".into();
            return;
        }
        let entries: Vec<MediaEntry> = entries
            .into_iter()
            .filter(|e| e.kind == MediaKind::Movie)
            .collect();
        if entries.is_empty() {
            self.status = "Nothing to scrape: only movie entries are scraped.".into();
            return;
        }
        let total = entries.len();
        let opts = ScrapeOptions {
            write_nfo: self.scrape_nfo,
            download_poster: self.scrape_poster,
            download_fanart: self.scrape_fanart,
        };
        // Optional endpoint overrides (tests / proxies); defaults to TMDB.
        let api_base = nonempty_env("OXIDE_TMDB_API_BASE");
        let image_base = nonempty_env("OXIDE_TMDB_IMAGE_BASE");
        let (tx, rx) = std::sync::mpsc::channel::<ScrapeEvent>();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker_ctx = ctx.clone();
        std::thread::spawn(move || {
            let client = match (api_base, image_base) {
                (Some(api), Some(images)) => TmdbClient::with_bases(key, api, images),
                _ => TmdbClient::new(key),
            };
            for (i, mut entry) in entries.into_iter().enumerate() {
                if worker_cancel.load(Ordering::Relaxed) {
                    break;
                }
                let title = entry.title.clone();
                if tx
                    .send(ScrapeEvent::Started {
                        index: i + 1,
                        title: title.clone(),
                    })
                    .is_err()
                {
                    break;
                }
                worker_ctx.request_repaint();
                match library::scrape_entry(&client, &entry, &opts) {
                    Ok(outcome) => {
                        library::apply_scraped(&mut entry, &outcome.movie);
                        if tx
                            .send(ScrapeEvent::Done {
                                entry: Box::new(entry),
                                warnings: outcome.warnings,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) => {
                        if tx
                            .send(ScrapeEvent::Failed {
                                title,
                                error: e.to_string(),
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                worker_ctx.request_repaint();
            }
            // Dropping `tx` closes the channel: the UI sees Disconnected and
            // finalizes the run.
        });
        self.scrape_failures.clear();
        self.scrape_summary.clear();
        self.scrape_job = Some(ScrapeJob {
            rx,
            total,
            finished: 0,
            ok: 0,
            failed: 0,
            current: format!("starting ({total} queued)…"),
            cancel,
        });
        self.status = format!(
            "Scraping {total} mov{} from TMDB…",
            if total == 1 { "ie" } else { "ies" }
        );
    }

    /// Apply worker events, store scraped entries, and finalize a finished run.
    fn step_scraper(&mut self, ctx: &egui::Context) {
        let (events, disconnected) = {
            let Some(job) = self.scrape_job.as_mut() else {
                return;
            };
            let mut events = Vec::new();
            let mut disconnected = false;
            loop {
                match job.rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            (events, disconnected)
        };

        for ev in events {
            match ev {
                ScrapeEvent::Started { index, title } => {
                    if let Some(job) = self.scrape_job.as_mut() {
                        job.current = format!("{index}/{} — {title}", job.total);
                    }
                }
                ScrapeEvent::Done { entry, warnings } => {
                    let mut entry = *entry;
                    if let Some(job) = self.scrape_job.as_mut() {
                        job.finished += 1;
                        job.ok += 1;
                    }
                    let title = entry.title.clone();
                    if let Some(lib) = self.library.as_mut() {
                        if let Err(e) = lib.upsert(&mut entry) {
                            self.scrape_failures
                                .push((title.clone(), format!("saving to library: {e}")));
                        }
                    }
                    for w in warnings {
                        self.scrape_failures.push((title.clone(), w));
                    }
                }
                ScrapeEvent::Failed { title, error } => {
                    if let Some(job) = self.scrape_job.as_mut() {
                        job.finished += 1;
                        job.failed += 1;
                    }
                    self.scrape_failures.push((title, error));
                }
            }
        }
        if self.scrape_failures.len() > 200 {
            let extra = self.scrape_failures.len() - 200;
            self.scrape_failures.drain(..extra);
        }

        if disconnected {
            if let Some(job) = self.scrape_job.take() {
                let stopped = job.finished < job.total;
                self.refresh_library();
                let msg = if stopped {
                    format!(
                        "Scrape stopped after {}/{} entries: {} ok, {} failed",
                        job.finished, job.total, job.ok, job.failed
                    )
                } else {
                    format!(
                        "Scrape finished: {} ok, {} failed ({} entries)",
                        job.ok, job.failed, job.total
                    )
                };
                self.scrape_summary = msg.clone();
                self.status = msg;
                ctx.request_repaint();
            }
        }
    }

    /// The "Scraper — TMDB" window: API key, sidecar options, scope, progress.
    fn scraper_window(&mut self, ctx: &egui::Context) {
        if !self.scrape_open {
            return;
        }
        let mut open = true;
        let frame = egui::Frame::none()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .rounding(Rounding::same(14.0))
            .shadow(egui::epaint::Shadow {
                offset: vec2(0.0, 14.0),
                blur: 36.0,
                spread: 0.0,
                color: Color32::from_black_alpha(150),
            })
            .inner_margin(Margin::same(18.0));
        egui::Window::new("Scraper — TMDB")
            .open(&mut open)
            .collapsible(false)
            .auto_sized()
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(464.0);
                // Keep the dialog inside short windows: the body scrolls only
                // when the window is too short to show it all.
                let max_body_h = (ctx.screen_rect().height() - 170.0).max(220.0);
                egui::ScrollArea::vertical()
                    .max_height(max_body_h)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_width(464.0);
                        ui.label(
                            RichText::new(
                                "Fetch metadata, posters, fanart and .nfo sidecars from \
                                 The Movie Database (TMDB).",
                            )
                            .size(13.0)
                            .color(TEXT_DIM),
                        );
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(
                                "Existing artwork and NFO files are never overwritten. \
                                 Only movie entries are scraped.",
                            )
                            .size(11.0)
                            .color(TEXT_MUTED),
                        );
                        ui.add_space(14.0);

                        section_card(ui, |ui| {
                            ui.label(
                                RichText::new("TMDB API KEY")
                                    .size(10.5)
                                    .strong()
                                    .color(TEXT_MUTED),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                let key_w = (ui.available_width() - 62.0).max(180.0);
                                let input = text_input(
                                    ui,
                                    "tmdb-key",
                                    &mut self.scrape_key,
                                    "v3 API key or v4 Read Access Token",
                                    key_w,
                                    Some(Icon::Key),
                                    true,
                                    true,
                                    false,
                                );
                                if input.clear_clicked {
                                    self.scrape_key.clear();
                                }
                                if button(ui, "Save", None, BtnKind::Secondary, true).clicked() {
                                    let key = self.scrape_key.trim().to_string();
                                    let saved = match self.library.as_mut() {
                                        Some(lib) => lib.set_setting(TMDB_KEY_SETTING, &key),
                                        None => Ok(()),
                                    };
                                    self.status = match saved {
                                        Ok(()) if key.is_empty() => "TMDB API key cleared.".into(),
                                        Ok(()) => "TMDB API key saved in library.db.".into(),
                                        Err(e) => format!("Could not save API key: {e}"),
                                    };
                                }
                            });
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(
                                    "Free key: themoviedb.org › Settings › API. Saved in library.db; \
                                     when empty, TMDB_API_KEY is used.",
                                )
                                .size(10.5)
                                .color(TEXT_MUTED),
                            );
                        });
                        ui.add_space(10.0);

                        section_card(ui, |ui| {
                            ui.label(
                                RichText::new("CREATE WHEN MISSING")
                                    .size(10.5)
                                    .strong()
                                    .color(TEXT_MUTED),
                            );
                            ui.add_space(4.0);
                            checkbox(ui, &mut self.scrape_nfo, "NFO metadata (.nfo)");
                            checkbox(ui, &mut self.scrape_poster, "Poster (<stem>-poster.jpg)");
                            checkbox(ui, &mut self.scrape_fanart, "Fanart (<stem>-fanart.jpg)");
                        });
                        ui.add_space(10.0);

                        section_card(ui, |ui| {
                            ui.label(
                                RichText::new("SCOPE")
                                    .size(10.5)
                                    .strong()
                                    .color(TEXT_MUTED),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if chip(ui, "All movies", !self.scrape_missing_only, true).clicked() {
                                    self.scrape_missing_only = false;
                                    self.scrape_missing_cache = None;
                                }
                                if chip(
                                    ui,
                                    "Only missing poster/NFO",
                                    self.scrape_missing_only,
                                    true,
                                )
                                .clicked()
                                {
                                    self.scrape_missing_only = true;
                                    self.scrape_missing_cache = None;
                                }
                            });
                        });
                        ui.add_space(14.0);

                        if self.scrape_job.is_some() {
                            if let Some(job) = self.scrape_job.as_mut() {
                                let progress = job.finished as f32 / job.total.max(1) as f32;
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Scraping").strong().color(TEXT));
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(format!("{:.0}%", progress * 100.0))
                                                .monospace()
                                                .color(ACCENT_LIGHT),
                                        );
                                    });
                                });
                                ui.add_space(6.0);
                                let bar_w = ui.available_width();
                                progress_bar(ui, progress, bar_w, 8.0, ACCENT);
                                ui.add_space(8.0);
                                ui.label(RichText::new(&job.current).size(13.0).color(TEXT));
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new(format!(
                                        "{} of {} done · {} ok · {} failed",
                                        job.finished, job.total, job.ok, job.failed
                                    ))
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                                ui.add_space(10.0);
                                let w = ui.available_width();
                                if button_full(
                                    ui,
                                    "Stop scrape",
                                    Some(Icon::Stop),
                                    BtnKind::DangerGhost,
                                    true,
                                    w,
                                )
                                .clicked()
                                {
                                    job.cancel.store(true, Ordering::Relaxed);
                                    self.status = "Stopping scrape after the current entry…".into();
                                }
                            }
                        } else {
                            let targets = self.scrape_candidate_count(self.scrape_missing_only);
                            let has_key = !self.tmdb_key().is_empty();
                            let can_scrape = targets > 0 && has_key;
                            let label = format!(
                                "Scrape {targets} mov{}",
                                if targets == 1 { "ie" } else { "ies" }
                            );
                            let w = ui.available_width();
                            if button_full(
                                ui,
                                &label,
                                Some(Icon::Sparkle),
                                BtnKind::Primary,
                                can_scrape,
                                w,
                            )
                            .clicked()
                            {
                                let entries = self.scrape_candidates(self.scrape_missing_only);
                                self.start_scrape(entries, ctx);
                            }
                            if targets == 0 {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new("Nothing to scrape: no movies match this scope.")
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                );
                            } else if !has_key {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(
                                        "Paste a TMDB API key above (or set TMDB_API_KEY) to enable scraping.",
                                    )
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                            }
                            if !self.scrape_summary.is_empty() {
                                ui.add_space(10.0);
                                ui.horizontal(|ui| {
                                    let (rect, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                                    let c = rect.center();
                                    ui.painter().circle_filled(
                                        c,
                                        9.5,
                                        Color32::from_rgba_unmultiplied(96, 211, 156, 34),
                                    );
                                    paint_icon(
                                        ui.painter(),
                                        Icon::Check,
                                        Rect::from_center_size(c, vec2(11.0, 11.0)),
                                        SUCCESS,
                                    );
                                    ui.label(RichText::new(&self.scrape_summary).size(12.0).color(TEXT));
                                });
                            }
                            if !self.scrape_failures.is_empty() {
                                ui.add_space(10.0);
                                ui.label(
                                    RichText::new(format!(
                                        "NOTES FROM THE LAST RUN ({})",
                                        self.scrape_failures.len()
                                    ))
                                    .size(10.5)
                                    .strong()
                                    .color(TEXT_MUTED),
                                );
                                ui.add_space(4.0);
                                egui::ScrollArea::vertical()
                                    .max_height(110.0)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        for (title, msg) in &self.scrape_failures {
                                            ui.label(
                                                RichText::new(format!("• {title}: {msg}"))
                                                    .size(11.0)
                                                    .color(TEXT_DIM),
                                            );
                                        }
                                    });
                            }
                        }
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(
                                "Tip: right-click any poster in the library to scrape just that film.",
                            )
                            .size(10.5)
                            .color(TEXT_MUTED),
                        );
                    });
            });
        self.scrape_open = open;
    }

    /// Small confirmation dialog for library removals (whole folder or a
    /// single entry). Media files on disk are never touched either way.
    fn confirm_remove_window(&mut self, ctx: &egui::Context) {
        let Some(target) = self.confirm_remove.clone() else {
            return;
        };
        let mut confirmed = false;
        let mut cancelled = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let screen = ctx.screen_rect();
        // Dim backdrop; clicking outside the dialog cancels.
        egui::Area::new(egui::Id::new("confirm_backdrop"))
            .order(egui::Order::Middle)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter()
                    .rect_filled(rect, Rounding::ZERO, Color32::from_black_alpha(150));
                if resp.clicked() {
                    cancelled = true;
                }
            });
        let frame = egui::Frame::none()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .rounding(Rounding::same(16.0))
            .shadow(egui::epaint::Shadow {
                offset: vec2(0.0, 16.0),
                blur: 40.0,
                spread: 0.0,
                color: Color32::from_black_alpha(170),
            })
            .inner_margin(Margin::same(20.0));
        egui::Window::new("Remove from library?")
            .title_bar(false)
            .collapsible(false)
            .auto_sized()
            .default_width(420.0)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .order(egui::Order::Foreground)
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(380.0);
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(vec2(38.0, 38.0), Sense::hover());
                    let c = rect.center();
                    ui.painter().circle_filled(
                        c,
                        19.0,
                        Color32::from_rgba_unmultiplied(240, 96, 108, 36),
                    );
                    paint_icon(
                        ui.painter(),
                        Icon::Warning,
                        Rect::from_center_size(c, vec2(20.0, 20.0)),
                        DANGER,
                    );
                    ui.add_space(2.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Remove from library?")
                                .size(17.0)
                                .strong()
                                .color(TEXT),
                        );
                        let sub = match &target {
                            ConfirmRemove::Folder(_) => {
                                "The folder and all of its entries will be forgotten."
                            }
                            ConfirmRemove::Entry(_) => "This item will be forgotten by Oxide.",
                        };
                        ui.label(RichText::new(sub).size(11.5).color(TEXT_MUTED));
                    });
                });
                ui.add_space(14.0);
                egui::Frame::none()
                    .fill(INPUT_BG)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .rounding(Rounding::same(10.0))
                    .inner_margin(Margin::symmetric(12.0, 10.0))
                    .show(ui, |ui| {
                        let w = ui.available_width();
                        ui.set_width(w);
                        let (name, path_text) = match &target {
                            ConfirmRemove::Folder(folder) => (
                                folder
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| folder.display().to_string()),
                                folder.display().to_string(),
                            ),
                            ConfirmRemove::Entry(path) => (
                                path.file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| path.display().to_string()),
                                path.display().to_string(),
                            ),
                        };
                        ui.label(RichText::new(name).size(13.5).strong().color(TEXT));
                        ui.add_space(2.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(path_text.clone()).size(11.0).color(TEXT_MUTED),
                            )
                            .truncate(),
                        )
                        .on_hover_text(path_text);
                    });
                ui.add_space(8.0);
                ui.label(
                    RichText::new("The media file(s) on disk are not deleted.")
                        .size(11.5)
                        .color(TEXT_MUTED),
                );
                ui.add_space(16.0);
                let row_w = ui.available_width();
                ui.allocate_ui_with_layout(
                    vec2(row_w, 34.0),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        if button(ui, "Remove", None, BtnKind::Danger, true).clicked() {
                            confirmed = true;
                        }
                        if button(ui, "Cancel", None, BtnKind::Secondary, true).clicked() {
                            cancelled = true;
                        }
                    },
                );
            });
        if cancelled {
            self.confirm_remove = None;
        } else if confirmed {
            self.confirm_remove = None;
            match target {
                ConfirmRemove::Folder(folder) => self.remove_folder(&folder),
                ConfirmRemove::Entry(path) => self.remove_entry(&path),
            }
        }
    }

    /// Remove one entry from the library (file untouched).
    fn remove_entry(&mut self, path: &Path) {
        let Some(lib) = self.library.as_mut() else {
            self.status = "Library database unavailable".into();
            return;
        };
        match lib.remove(path) {
            Ok(true) => {
                self.refresh_library();
                self.status = "Removed from library.".into();
            }
            Ok(false) => self.status = "Already not in the library.".into(),
            Err(e) => self.status = format!("Could not remove entry: {e}"),
        }
    }

    /// Seconds of playback elapsed so far (across pause boundaries).
    ///
    /// When audio is playing it is the master clock: the sound card paces
    /// samples in real time, so deriving the timeline from sample counts
    /// keeps video, subtitles and the seek bar locked to what is heard.
    /// (Previously video ran on a free `Instant` clock started at open():
    /// the two independent clocks drifted apart and video then caught up
    /// in bursts — the main source of unsteady playback. The ~10–30 ms of
    /// rodio/cpal look-ahead is a constant, sub-frame offset.)
    /// Silent video (or a failed audio device) falls back to the
    /// `clock`/`paused_at` wall clock.
    fn elapsed_secs(&self) -> f64 {
        if let Some(audio) = &self.audio {
            return audio.position() + self.audio_delay_secs;
        }
        let base = self.paused_at;
        match &self.clock {
            Some(start) => base + start.elapsed().as_secs_f64(),
            None => base,
        }
    }

    /// The currently selected subtitle track (None when off).
    fn selected_subtitle_track(&self) -> Option<&SubtitleTrack> {
        if self.sub_selected == 0 {
            return None;
        }
        self.sub_tracks.get(self.sub_selected - 1)
    }

    /// (Re)load the cues of the selected subtitle track. External tracks
    /// parse from their file; embedded tracks are extracted from the media
    /// (converted to SRT by ffmpeg) — image-based embedded tracks report
    /// why they have no cues instead of failing silently.
    fn load_selected_subtitles(&mut self) {
        let Some(track) = self.selected_subtitle_track().cloned() else {
            self.sub_cues = Vec::new();
            return;
        };
        if let Some(stream_index) = track.stream_index {
            match decode::resolve() {
                Some(bin) => match decode::load_embedded_cues(&track.path, &bin, stream_index) {
                    Ok(cues) => self.sub_cues = cues,
                    Err(e) => {
                        self.sub_cues = Vec::new();
                        self.status = format!("Embedded subtitles ({}): {e}", track.label);
                    }
                },
                None => {
                    self.sub_cues = Vec::new();
                    self.status =
                        "Embedded subtitles unavailable — FFmpeg not found.".into();
                }
            }
        } else {
            self.sub_cues = decode::load_cues(&track.path).unwrap_or_default();
        }
    }

    /// Build the subtitle track list for a just-opened file: ranked external
    /// sidecars first, then embedded streams from the probe. Auto-selection:
    /// a matching external sidecar wins; otherwise a default/forced embedded
    /// track (the muxer's stated preference); otherwise none (unrelated
    /// folder subtitles are never forced on the viewer).
    fn setup_subtitles_for(&mut self, media: &Path, embedded: &[decode::SubtitleTrackInfo]) {
        let external = decode::find_subtitles(media);
        let external_sel = subtitle_auto_select(media, &external);
        let external_count = external.len();
        self.sub_tracks = external;
        for (i, track) in embedded.iter().enumerate() {
            self.sub_tracks.push(SubtitleTrack {
                path: media.to_path_buf(),
                label: format!("Embedded · {}", track.label(i)),
                stream_index: Some(track.index),
            });
        }
        self.sub_selected = if external_sel > 0 {
            external_sel
        } else {
            match embedded.iter().position(|t| t.is_default || t.is_forced) {
                Some(pos) => external_count + pos + 1,
                None => 0,
            }
        };
        self.load_selected_subtitles();
    }

    /// Let the user pick their own subtitle file (.srt/.vtt/.ass/.ssa), add
    /// it to the track list, and select it.
    fn pick_subtitle_file(&mut self) {
        let Some(file) = rfd::FileDialog::new()
            .set_title("Choose a subtitle file")
            .add_filter("Subtitles", &["srt", "vtt", "ass", "ssa"])
            .pick_file()
        else {
            return;
        };
        self.add_subtitle_path(&file);
    }

    /// Add `file` to the subtitle track list (if new), select it and load
    /// its cues. Shared by the file picker and dropping a subtitle onto a
    /// playing video.
    fn add_subtitle_path(&mut self, file: &Path) {
        let file = file.to_path_buf();
        let label = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| file.display().to_string());
        match self
            .sub_tracks
            .iter()
            .position(|t| t.stream_index.is_none() && t.path == file)
        {
            Some(pos) => self.sub_selected = pos + 1,
            None => {
                self.sub_tracks.push(SubtitleTrack {
                    path: file.clone(),
                    label: label.clone(),
                    stream_index: None,
                });
                self.sub_selected = self.sub_tracks.len();
            }
        }
        self.load_selected_subtitles();
        self.status = if self.sub_cues.is_empty() {
            format!("Subtitles: {label} (no cues parsed — unsupported or empty file?)")
        } else {
            format!("Subtitles: {label} ({} cues)", self.sub_cues.len())
        };
    }

    /// The cue visible at the current playback position, if any.
    /// Cues are sorted by start time (parser guarantee), so binary-search
    /// for the first cue ending after `pos` instead of linearly scanning
    /// the whole film's cues on every repaint.
    fn active_cue(&self) -> Option<&Cue> {
        if self.sub_cues.is_empty() {
            return None;
        }
        // Positive delay shifts every cue later: subtract it from the
        // playback position when looking up the active cue.
        let pos = self.elapsed_secs() - self.sub_delay_secs;
        let idx = self
            .sub_cues
            .partition_point(|c| c.end.as_secs_f64() <= pos);
        self.sub_cues
            .get(idx)
            .filter(|c| pos >= c.start.as_secs_f64())
    }

    /// Open an `.m3u`/`.m3u8` playlist file (address bar / picker): its
    /// local entries become the queue, in file order. Returns whether the
    /// path was treated as a playlist at all.
    fn open_playlist(&mut self, ctx: &egui::Context, path: &Path) -> bool {
        if !is_playlist_path(path) {
            return false;
        }
        match decode::load_playlist(path) {
            Ok(entries) if !entries.is_empty() => {
                self.open_queued(ctx, entries, 0);
            }
            Ok(_) => {
                self.status =
                    "Playlist has no playable local entries (only comments or remote streams)."
                        .into();
            }
            Err(e) => {
                self.status = format!("Could not read playlist: {e}");
            }
        }
        true
    }

    /// Open a single media file on its own (address bar / file picker).
    fn open(&mut self, ctx: &egui::Context, path: &Path) {
        if self.open_playlist(ctx, path) {
            return;
        }
        let prev_queue = std::mem::take(&mut self.queue);
        let prev_pos = self.queue_pos;
        let prev_shuffle_state = self.shuffle_state.take();
        self.queue = vec![path.to_path_buf()];
        self.queue_pos = 0;
        if let Err(e) = self.open_current(ctx) {
            self.status = e;
            if self.info.is_some() {
                self.queue = prev_queue;
                self.queue_pos = prev_pos;
                self.shuffle_state = prev_shuffle_state;
            }
        }
    }

    /// Replace the playback queue (visible library cards in display order, or
    /// every file dropped together) and start playing at `start`.
    fn open_queued(&mut self, ctx: &egui::Context, queue: Vec<PathBuf>, start: usize) {
        if queue.is_empty() {
            return;
        }
        let start = start.min(queue.len() - 1);
        let prev_queue = std::mem::take(&mut self.queue);
        let prev_pos = self.queue_pos;
        let prev_shuffle_state = self.shuffle_state.take();
        self.queue = queue;
        self.queue_pos = start;
        if self.shuffle && self.queue.len() > 1 {
            self.shuffle_current_queue(shuffle_seed());
        }
        if let Err(e) = self.open_current(ctx) {
            self.status = e;
            if self.info.is_some() {
                self.queue = prev_queue;
                self.queue_pos = prev_pos;
                self.shuffle_state = prev_shuffle_state;
            }
        }
    }

    /// The queue built from the library grid for clicking `path`: every entry
    /// currently passing the search/kind filters, in display order, plus the
    /// index of `path` within it.
    fn library_queue_for(&mut self, path: &Path) -> (Vec<PathBuf>, usize) {
        let needle = self.search.trim().to_lowercase();
        let kind = self.kind_filter;
        let continue_only = self.continue_only;
        let order = self.display_order().to_vec();
        let mut queue = Vec::new();
        let mut start = 0usize;
        for idx in order {
            if !self.entry_visible(idx, &needle, kind, continue_only) {
                continue;
            }
            let entry_path = &self.entries[idx].path;
            if entry_path == path {
                start = queue.len();
            }
            queue.push(entry_path.clone());
        }
        (queue, start)
    }

    /// Play a library card, queueing the other currently visible cards in
    /// grid order so Next/Previous and auto-advance walk the shelf.
    fn play_from_library(&mut self, ctx: &egui::Context, path: &Path) {
        let (queue, start) = self.library_queue_for(path);
        if queue.is_empty() {
            self.open(ctx, path);
        } else {
            self.open_queued(ctx, queue, start);
        }
    }

    /// Open the file at the current queue position: probe it, spawn the
    /// video/audio sidecars, resume from the saved position when there is one,
    /// and start playback. Returns an error description on failure.
    ///
    /// Opening is transactional: the replacement sidecars are created before
    /// the current session is torn down, so a missing/unplayable item leaves
    /// the current playback untouched.
    fn open_current(&mut self, ctx: &egui::Context) -> Result<(), String> {
        let Some(path) = self.queue.get(self.queue_pos).cloned() else {
            return Err("Nothing queued".into());
        };
        let path = path.as_path();

        if !path.is_file() {
            return Err(format!("Not a file: {}", path.display()));
        }

        let Some(bin) = decode::resolve() else {
            return Err("FFmpeg not found — set OXIDE_FFMPEG_DIR or add it to PATH".into());
        };

        let info = decode::probe::probe(path, &bin);
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if !info.has_video && !info.has_audio {
            if bin.ffprobe.is_none() {
                return Err(
                    "ffmpeg was found without ffprobe — Oxide needs ffprobe to probe media"
                        .into(),
                );
            }
            return Err(format!("No playable streams in {name}"));
        }
        if info.has_video && (info.width == 0 || info.height == 0) {
            return Err(format!("Invalid video stream in {name}"));
        }

        // Resume where the viewer last stopped, if the library remembers a
        // position well inside the film.
        let total = info.duration.map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let saved = self
            .library
            .as_ref()
            .and_then(|lib| lib.progress(path).ok().flatten());
        let resume = resume_position(saved, total);

        // Video sidecar (when the file has a video stream).
        let decoder = if info.has_video {
            match VideoDecoder::open(
                path,
                &bin,
                info.width,
                info.height,
                info.fps,
                resume,
                VIDEO_HWACCEL,
                self.speed,
            ) {
                Ok(d) => Some(d),
                Err(e) => return Err(format!("Decoder failed: {e}")),
            }
        } else {
            None
        };

        // Audio sidecar (when the file has an audio stream). On a video file an
        // audio failure is non-fatal: the picture still plays. Open it
        // *paused* (open_paused, not open-then-pause) so the new file cannot
        // blip over the outgoing stream before the swap below, and apply the
        // effective volume — a muted session must stay silent on the new
        // file instead of jumping to the pre-mute level.
        let mut audio_note = String::new();
        let mut audio = if info.has_audio {
            let audio_seek = resume.map(|r| self.audio_seek_target(r));
            match AudioPlayer::open_paused(
                path,
                &bin,
                info.duration,
                audio_seek,
                info.audio_tracks.first().map(|t| t.index),
                self.speed,
            ) {
                Ok(mut a) => {
                    a.set_volume(effective_volume(self.volume, self.muted));
                    Some(a)
                }
                Err(e) => {
                    if decoder.is_none() {
                        return Err(format!("Audio output failed: {e}"));
                    }
                    audio_note = format!(" (audio unavailable: {e})");
                    None
                }
            }
        } else {
            None
        };

        // Embedded subtitle metadata survives the `info` move below.
        let embedded_subtitles = info.subtitle_tracks.clone();

        // Both replacement streams are live: now tear down the outgoing
        // session (persisting its playback position) and swap in the new one.
        self.stop_playback();
        if let Some(a) = audio.as_mut() {
            a.play();
        }
        let start_at = resume.unwrap_or(0.0);
        self.frame_dur = scaled_frame_dur(&info, self.speed);
        self.surface = if info.has_video { Surface::Video } else { Surface::Audio };
        self.info = Some(info);
        self.decoder = decoder;
        self.audio = audio;
        self.playing = true;
        self.clock = Some(Instant::now());
        self.paused_at = start_at;
        self.anchor = start_at;
        self.shown = 0;
        self.ended = false;
        self.gapless_pending = None;
        self.gapless_attempted = false;
        self.last_progress_save = Instant::now();
        // Keep the address field in sync with what is actually playing
        // (clicking a library card used to leave stale text in it).
        self.path_input = path.display().to_string();
        // Subtitles: external sidecars next to the file (auto-select the
        // best *match* — unrelated folder subtitles stay in the picker but
        // are never forced on the viewer) plus embedded streams (a
        // default/forced one auto-selects when no external match exists).
        self.setup_subtitles_for(path, &embedded_subtitles);
        self.status = match resume {
            Some(t) => format!("Playing {name}{audio_note} — resumed at {}", fmt_secs(t)),
            None => format!("Playing {name}{audio_note}"),
        };
        // Kick the repaint loop so the first frame appears promptly.
        ctx.request_repaint();
        Ok(())
    }

    /// Act on files dropped onto the window this frame: media files are queued
    /// and played in drop order, a folder is scanned into the library, and a
    /// subtitle file dropped onto a playing video is loaded onto it (the
    /// behaviour every other player has; previously it tried to *play* the
    /// .srt and failed).
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if dropped.is_empty() {
            return;
        }
        let mut folders: Vec<PathBuf> = Vec::new();
        let mut subtitles: Vec<PathBuf> = Vec::new();
        let mut files: Vec<PathBuf> = Vec::new();
        for path in dropped {
            if path.is_dir() {
                folders.push(path);
            } else if path.is_file() && is_subtitle_path(&path) {
                subtitles.push(path);
            } else if path.is_file() && is_playlist_path(&path) {
                // A dropped playlist expands into the queue at its drop
                // position, in file order.
                match decode::load_playlist(&path) {
                    Ok(entries) => files.extend(entries),
                    Err(e) => {
                        self.status = format!("Could not read playlist {}: {e}", path.display());
                    }
                }
            } else if path.is_file() {
                files.push(path);
            }
        }
        // A subtitle dropped with media is meant for the playing/opening
        // film: apply it after any new playback starts (or immediately when
        // media is already loaded and no new file was dropped).
        let pending_sub = subtitles.first().cloned();
        if !files.is_empty() {
            self.open_queued(ctx, files, 0);
        }
        if let Some(sub) = pending_sub {
            if self.info.is_some() {
                self.add_subtitle_path(&sub);
            } else {
                self.status =
                    "Subtitle dropped with nothing playing — play a file first, then drop it."
                        .into();
            }
        }
        if let Some(folder) = folders.first() {
            self.scan_folder(folder);
        }
    }

    /// Tear down the current playback session, remembering where playback
    /// stopped so the file can resume later.
    fn stop_playback(&mut self) {
        self.pending_click_at = None;
        self.scrub_pos = None;
        if let Some(info) = self.info.clone() {
            let total = info.duration.map(|d| d.as_secs_f64()).unwrap_or(0.0);
            let elapsed = self.elapsed_secs();
            self.persist_progress(&info.path, elapsed, total, self.ended);
        }
        if let Some(mut dec) = self.decoder.take() {
            dec.stop();
        }
        if let Some(mut audio) = self.audio.take() {
            audio.stop();
        }
        self.texture = None;
        self.info = None;
        self.playing = false;
        self.clock = None;
        self.paused_at = 0.0;
        self.anchor = 0.0;
        self.shown = 0;
        self.ended = false;
        self.surface = Surface::Idle;
        self.sub_tracks.clear();
        self.sub_selected = 0;
        self.sub_cues.clear();
        self.sub_delay_secs = 0.0;
        self.audio_delay_secs = 0.0;
        self.audio_track_sel = 0;
        self.gapless_pending = None;
        self.gapless_attempted = false;
    }

    /// Explicit Stop (transport button): tear down playback and end the
    /// playback session, clearing the queue so Next/Previous cannot resume it.
    fn stop_from_user(&mut self) {
        self.stop_playback();
        self.queue.clear();
        self.queue_pos = 0;
        self.shuffle_state = None;
        // Reload so watched/progress badges and the Continue shelf reflect
        // the session that just ended.
        self.refresh_library();
    }

    /// Write (or clear, when not worth resuming) the playback position of
    /// `path` in the library settings table.
    fn persist_progress(&mut self, path: &Path, elapsed: f64, total: f64, ended: bool) {
        let Some(lib) = self.library.as_mut() else {
            return;
        };
        let secs = progress_to_save(elapsed, total, ended).unwrap_or(0.0);
        let _ = lib.set_progress(path, secs);
        // Watched/last-played bookkeeping rides along with every save:
        // finishing marks watched; a mid-watch save clears any stale
        // watched mark (replaying a finished film puts it back in
        // Continue Watching) and stamps recency for shelf ordering.
        if ended {
            let _ = lib.set_watched(path, true);
            let _ = lib.set_last_played(path, unix_now_secs());
        } else if secs > 0.0 {
            let _ = lib.set_watched(path, false);
            let _ = lib.set_last_played(path, unix_now_secs());
        }
    }

    /// Save the current playback position (used on pause and every few
    /// seconds while playing so a crash or forced close does not lose it).
    fn save_current_progress(&mut self) {
        let Some(info) = self.info.clone() else {
            return;
        };
        let total = info.duration.map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let elapsed = self.elapsed_secs();
        self.persist_progress(&info.path, elapsed, total, self.ended);
        self.last_progress_save = Instant::now();
    }

    /// Queue slot the gapless successor should come from: the next item,
    /// wrapping under repeat-all, or the current item under repeat-one
    /// (a seamless loop). `None` at a plain end-of-queue.
    fn gapless_target_pos(&self) -> Option<usize> {
        if self.queue.is_empty() || self.queue_pos >= self.queue.len() {
            return None;
        }
        if self.repeat_mode == RepeatMode::One {
            Some(self.queue_pos)
        } else if self.queue_pos + 1 < self.queue.len() {
            Some(self.queue_pos + 1)
        } else if self.repeat_mode == RepeatMode::All {
            Some(0)
        } else {
            None
        }
    }

    /// Try to queue the next item gaplessly in the audio sink (audio-only
    /// playback). One attempt per item: probing/spawn failures fall back to
    /// the ordinary finish→open advance. Video items are never preloaded —
    /// their decoder restart dominates the gap anyway.
    fn try_start_gapless(&mut self) {
        self.gapless_attempted = true;
        let Some(target_pos) = self.gapless_target_pos() else {
            return;
        };
        let path = self.queue[target_pos].clone();
        if !path.is_file() {
            return;
        }
        let Some(bin) = decode::resolve() else {
            return;
        };
        let info = decode::probe::probe(&path, &bin);
        if !info.has_audio || info.has_video || info.duration.is_none() {
            return;
        }
        let total = info.duration.map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let saved = self
            .library
            .as_ref()
            .and_then(|lib| lib.progress(&path).ok().flatten());
        let resume = resume_position(saved, total);
        let track = info.audio_tracks.first().map(|t| t.index);
        if let Some(audio) = self.audio.as_mut() {
            if audio
                .append_next(&path, &bin, info.duration, resume, track, self.speed)
                .is_ok()
            {
                self.gapless_pending = Some(GaplessPending {
                    target_pos,
                    info,
                    resume,
                });
            }
        }
    }

    /// The audio player promoted its queued successor (current source
    /// exhausted): swap the UI session to it. The previous item finished
    /// naturally (watched, progress cleared); playback itself never
    /// stopped — the mixer is already delivering successor samples.
    fn complete_gapless_transition(&mut self) {
        let Some(pending) = self.gapless_pending.take() else {
            return;
        };
        let previous_pos = self.queue_pos;
        if let Some(prev) = self.info.clone() {
            self.persist_progress(&prev.path, 0.0, 0.0, true);
        }
        let path = pending.info.path.clone();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let embedded = pending.info.subtitle_tracks.clone();
        let repeat_one = self.repeat_mode == RepeatMode::One && pending.target_pos == previous_pos;
        self.queue_pos = pending.target_pos;
        self.info = Some(pending.info);
        self.surface = Surface::Audio;
        self.decoder = None;
        self.texture = None;
        self.ended = false;
        self.playing = true;
        self.gapless_attempted = false;
        let start_at = pending.resume.unwrap_or(0.0);
        self.paused_at = start_at;
        self.anchor = start_at;
        self.shown = 0;
        self.last_progress_save = Instant::now();
        self.path_input = path.display().to_string();
        self.setup_subtitles_for(&path, &embedded);
        self.status = if repeat_one {
            format!("Repeat one — {name}")
        } else {
            match pending.resume {
                Some(t) => format!("Playing {name} — resumed at {}", fmt_secs(t)),
                None => format!("Playing {name}"),
            }
        };
    }

    /// Handle the end of the current file: clear its resume point, then
    /// auto-advance to the next playable queue item when there is one.
    fn finish_playback(&mut self, ctx: &egui::Context) {
        self.ended = true;
        self.playing = false;
        if let Some(audio) = self.audio.as_mut() {
            audio.pause();
        }
        // Watched to the end: no resume point.
        if let Some(info) = self.info.clone() {
            self.persist_progress(&info.path, 0.0, 0.0, true);
        }
        self.last_progress_save = Instant::now();
        // Repeat-one: restart this item instead of advancing. (The wall
        // clock is still armed — finish_playback does not clear it — so
        // the seek respawns in the playing state, like Replay.)
        if self.repeat_mode == RepeatMode::One && self.info.is_some() {
            let name = self
                .info
                .as_ref()
                .and_then(|i| i.path.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            match self.seek_to(0.0) {
                Ok(()) => {
                    self.status = format!("Repeat one — {name}");
                    return;
                }
                Err(e) => {
                    self.status = format!("Repeat failed ({e}) — advancing instead.");
                }
            }
        }
        match self.advance_to_next(ctx) {
            QueueStep::Started => {}
            QueueStep::EndOfQueue => self.status = "Playback ended.".into(),
            QueueStep::Failed(e) => {
                self.status = format!("Playback ended — could not play next item: {e}");
            }
        }
    }

    /// Open the next playable item after the current queue position, skipping
    /// missing/unplayable files. On failure the queue position is restored and
    /// the current playback is left untouched (opening is transactional).
    fn advance_to_next(&mut self, ctx: &egui::Context) -> QueueStep {
        let original = self.queue_pos;
        let mut last_error = None;
        // Forward candidates first; with Repeat-all the search wraps to
        // the start of the queue (ending with the current item itself, so
        // a one-item queue restarts). Every candidate is tried at most
        // once, so an all-broken queue cannot loop forever.
        let mut candidates: Vec<usize> = ((original + 1)..self.queue.len()).collect();
        if self.repeat_mode == RepeatMode::All && !self.queue.is_empty() {
            candidates.extend(0..=original.min(self.queue.len() - 1));
        }
        for pos in candidates {
            if pos >= self.queue.len() {
                continue;
            }
            self.queue_pos = pos;
            match self.open_current(ctx) {
                Ok(()) => return QueueStep::Started,
                Err(e) => last_error = Some(e),
            }
        }
        self.queue_pos = original;
        match last_error {
            Some(e) => QueueStep::Failed(e),
            None => QueueStep::EndOfQueue,
        }
    }

    /// Reorder `queue` with the permutation from [`shuffled_indices`],
    /// keeping the currently loaded item current, and remember the
    /// original order for [`App::unshuffle_current_queue`].
    fn shuffle_current_queue(&mut self, seed: u64) {
        if self.queue.len() < 2 {
            self.shuffle_state = None;
            return;
        }
        let before = self.queue.clone();
        let old_pos = self.queue_pos.min(before.len() - 1);
        let map = shuffled_indices(before.len(), seed);
        self.queue = map.iter().map(|&old| before[old].clone()).collect();
        self.queue_pos = map.iter().position(|&old| old == old_pos).unwrap_or(0);
        self.shuffle_state = Some(ShuffleState { before, map });
    }

    /// Restore the queue order saved by [`App::shuffle_current_queue`],
    /// keeping the currently loaded item current (by identity of its
    /// pre-shuffle index, so duplicate paths are handled correctly).
    fn unshuffle_current_queue(&mut self) {
        let Some(state) = self.shuffle_state.take() else {
            return;
        };
        let current_old = state.map.get(self.queue_pos).copied();
        self.queue = state.before;
        self.queue_pos = match current_old {
            Some(old) if old < self.queue.len() => old,
            _ => self.queue_pos.min(self.queue.len().saturating_sub(1)),
        };
    }

    /// Toggle shuffle mode: reorders the current queue (restoring the
    /// original order when turned back off) and applies to queues built
    /// afterwards while on.
    fn toggle_shuffle(&mut self) {
        if self.shuffle {
            self.shuffle = false;
            self.unshuffle_current_queue();
            self.status = "Shuffle off.".into();
        } else {
            self.shuffle = true;
            if self.queue.len() > 1 {
                self.shuffle_current_queue(shuffle_seed());
            }
            self.status = "Shuffle on.".into();
        }
    }

    /// Insert `path` into the queue right after the current item (or at the
    /// front if nothing is playing), without interrupting playback.
    fn queue_insert_after_current(&mut self, path: &Path) {
        let was_empty = self.queue.is_empty();
        let insert_at = if was_empty { 0 } else { self.queue_pos + 1 };
        self.queue.insert(insert_at, path.to_path_buf());
        if was_empty {
            self.queue_pos = 0;
        } else if insert_at <= self.queue_pos {
            // Inserted before or at current position: shift position forward.
            self.queue_pos += 1;
        }
    }

    /// Append `path` to the end of the queue.
    fn queue_push(&mut self, path: &Path) {
        self.queue.push(path.to_path_buf());
    }

    /// Jump to the next item in the queue (N / Next button).
    fn play_next(&mut self, ctx: &egui::Context) {
        match self.advance_to_next(ctx) {
            QueueStep::Started => {}
            QueueStep::EndOfQueue => self.status = "No next item in the queue.".into(),
            QueueStep::Failed(e) => self.status = format!("Could not play next item: {e}"),
        }
    }

    /// Standard player behaviour for Previous (P / Prev button): more than
    /// 3 s into the current item it restarts that item; near the start (or
    /// after it ended) it moves to the previous queue item.
    fn play_prev(&mut self, ctx: &egui::Context) {
        if self.info.is_none() && self.queue.is_empty() {
            return;
        }
        if self.queue_pos == 0 || (!self.ended && self.elapsed_secs() > 3.0) {
            if self.info.is_some() {
                if let Err(e) = self.seek_to(0.0) {
                    self.status = format!("Seek error: {e}");
                }
            }
            return;
        }
        let original = self.queue_pos;
        let mut last_error = None;
        let mut pos = original;
        while pos > 0 {
            pos -= 1;
            self.queue_pos = pos;
            match self.open_current(ctx) {
                Ok(()) => return,
                Err(e) => last_error = Some(e),
            }
        }
        self.queue_pos = original;
        match last_error {
            None => self.status = "No previous item in the queue.".into(),
            Some(e) => self.status = format!("Could not play previous item: {e}"),
        }
    }

    /// Pause or resume playback. If playback already ended, replay from the
    /// start instead.
    fn toggle_play(&mut self) {
        if self.info.is_none() {
            return; // nothing loaded: Play/Pause must not arm a phantom clock
        }
        if self.ended {
            if let Err(e) = self.seek_to(0.0) {
                self.status = format!("Replay failed: {e}");
            }
            return;
        }
        match self.clock {
            // Currently playing → pause: freeze the clock and the audio sink.
            Some(start) => {
                self.paused_at += start.elapsed().as_secs_f64();
                self.clock = None;
                self.playing = false;
                if let Some(audio) = self.audio.as_mut() {
                    audio.pause();
                }
                self.save_current_progress();
            }
            // Paused → resume: restart the clock from the frozen point.
            None => {
                self.clock = Some(Instant::now());
                self.playing = true;
                if let Some(audio) = self.audio.as_mut() {
                    audio.play();
                }
            }
        }
    }

    /// Seek to `t` seconds by relaunching the sidecar(s) from that offset
    /// at the current playback speed.
    fn seek_to(&mut self, t: f64) -> Result<(), String> {
        let speed = self.speed;
        self.respawn_at(t, speed)?;
        self.status = format!("Seeked to {}", fmt_secs(t.max(0.0)));
        Ok(())
    }

    /// Change the playback speed, restarting the sidecars at the current
    /// position. With nothing loaded it only records the rate for the next
    /// file. On failure the previous rate stays in effect everywhere.
    fn set_speed(&mut self, speed: f64) -> Result<(), String> {
        let speed = sanitize_ui_speed(speed);
        if self.info.is_none() {
            self.speed = speed;
            self.save_speed_setting();
            return Ok(());
        }
        if (self.speed - speed).abs() < f64::EPSILON {
            return Ok(());
        }
        let t = self.elapsed_secs();
        self.respawn_at(t, speed)?;
        self.speed = speed;
        self.save_speed_setting();
        self.status = format!("Speed {}", speed_label(speed));
        Ok(())
    }

    /// Cycle to the next preset speed (transport-bar speed button).
    fn cycle_speed(&mut self) {
        let target = next_speed(self.speed);
        if let Err(e) = self.set_speed(target) {
            self.status = format!("Speed change failed: {e}");
        }
    }

    /// Persist the current speed in the library settings table.
    fn save_speed_setting(&mut self) {
        if let Some(lib) = self.library.as_mut() {
            let _ = lib.set_setting("speed", &format!("{:.3}", self.speed));
        }
    }

    /// Relaunch both sidecars at media position `t` and rate `speed`,
    /// keeping the current play/pause state.
    ///
    /// Transactional: both replacement sidecars are spawned before the old
    /// ones are torn down, so a failure on either stream leaves the current
    /// playback (both streams, anchors, clock and — for speed changes —
    /// the running rate) exactly as it was. Seeking while paused stays
    /// paused (previously every seek forced playback to resume, so
    /// scrubbing a paused film unexpectedly started it); only a session
    /// whose clock is armed counts as playing, which also covers Replay
    /// and repeat-one after `finish_playback` set `playing = false` but
    /// left the clock armed.
    fn respawn_at(&mut self, t: f64, speed: f64) -> Result<(), String> {
        let Some(info) = self.info.clone() else {
            return Err("nothing loaded".into());
        };
        let Some(bin) = decode::resolve() else {
            return Err("FFmpeg not found".into());
        };
        let t = if t.is_finite() { t.max(0.0) } else { 0.0 };
        let speed = sanitize_ui_speed(speed);
        let was_playing = self.clock.is_some();

        // Spawn the replacement video decoder first, without touching the
        // running one.
        let new_decoder = if info.has_video {
            Some(
                VideoDecoder::open(
                    &info.path,
                    &bin,
                    info.width,
                    info.height,
                    info.fps,
                    Some(t),
                    VIDEO_HWACCEL,
                    speed,
                )
                .map_err(|e| format!("video seek failed: {e}"))?,
            )
        } else {
            None
        };

        // Audio respawn is transactional internally (seek at the same rate,
        // or a rate switch that rolls back on failure), and it preserves
        // its own play/pause state — so on failure we only need to drop
        // the freshly opened video decoder. Note the audio player tracks
        // `self.playing` via play()/pause(), which toggle_play keeps in
        // sync with the clock, so no explicit play() here: forcing play
        // would un-pause a paused seek.
        // Compute the audio seek target before the mutable borrow of self.audio.
        let audio_target = self.audio_seek_target(t);
        if let Some(audio) = self.audio.as_mut() {
            if let Err(e) = audio.seek_to_at_speed(audio_target, speed) {
                if let Some(mut dec) = new_decoder {
                    dec.stop();
                }
                return Err(format!("audio seek failed: {e}"));
            }
            // Sync the sink to the App-level state: after finish_playback
            // the audio was paused at EOF while the App clock stayed
            // armed, so "preserve the sink's own flag" would leave Replay
            // and repeat-one silent. play()/pause() are idempotent.
            if was_playing {
                audio.play();
            } else {
                audio.pause();
            }
        }

        // Both streams are live at `t`: swap them in (the texture stays
        // allocated and is overwritten by the new frames).
        if let Some(mut dec) = self.decoder.take() {
            dec.stop();
        }
        self.decoder = new_decoder;

        // The seek discarded any queued gapless successor (in the core
        // player too); a fresh preload may be attempted near the new end.
        self.gapless_pending = None;
        self.gapless_attempted = false;
        self.frame_dur = scaled_frame_dur(&info, speed);
        self.paused_at = t;
        self.anchor = t;
        self.shown = 0;
        self.ended = false;
        if was_playing {
            self.clock = Some(Instant::now());
            self.playing = true;
        } else {
            self.clock = None;
            self.playing = false;
        }
        let total = info.duration.map(|d| d.as_secs_f64()).unwrap_or(0.0);
        self.persist_progress(&info.path, t, total, false);
        self.last_progress_save = Instant::now();
        Ok(())
    }

    /// Enter or leave fullscreen (window-manager level, via `ViewportCommand`).
    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        if self.fullscreen != on {
            self.fullscreen = on;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
        }
    }

    /// Toggle fullscreen on/off.
    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.set_fullscreen(ctx, !self.fullscreen);
    }

    /// Keyboard transport shortcuts while something is loaded:
    /// `K` play/pause, `J`/`L` (or ←/→) ∓10 s, `↑`/`↓` volume,
    /// `M` mute, `F` fullscreen, `N`/`P` next/previous queue item, and
    /// `[`/`]` subtitle delay while a subtitle track is selected. Ignored
    /// while typing in a text field.
    /// (Space is deliberately not bound: it also activates the focused
    /// button, which would double-toggle after using the transport bar.)
    fn player_shortcuts(&mut self, ctx: &egui::Context) {
        if self.info.is_none() || ctx.wants_keyboard_input() {
            return;
        }
        let total = self
            .info
            .as_ref()
            .and_then(|i| i.duration.map(|d| d.as_secs_f64()))
            .unwrap_or(0.0);
        if ctx.input(|i| i.key_pressed(egui::Key::K)) {
            self.toggle_play();
        }
        let seek_delta = if ctx.input(|i| i.key_pressed(egui::Key::J))
            || ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft))
        {
            -10.0
        } else if ctx.input(|i| i.key_pressed(egui::Key::L))
            || ctx.input(|i| i.key_pressed(egui::Key::ArrowRight))
        {
            10.0
        } else {
            0.0
        };
        if seek_delta != 0.0 {
            let mut t = (self.elapsed_secs() + seek_delta).max(0.0);
            if total > 0.0 {
                t = t.min(total);
            }
            if let Err(e) = self.seek_to(t) {
                self.status = format!("Seek error: {e}");
            }
        }
        // Independent checks (not else-if): pressing two transport keys in
        // the same frame — e.g. ↑ and M — must apply both.
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
            self.set_volume((self.volume + 0.05).min(1.0));
            self.save_volume_setting();
        }
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
            self.set_volume((self.volume - 0.05).max(0.0));
            self.save_volume_setting();
        }
        if ctx.input(|i| i.key_pressed(egui::Key::M)) {
            self.toggle_mute();
        }
        if ctx.input(|i| i.key_pressed(egui::Key::F)) {
            self.toggle_fullscreen(ctx);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::N)) {
            self.play_next(ctx);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::P)) {
            self.play_prev(ctx);
        }
        if self.sub_selected != 0 {
            if ctx.input(|i| i.key_pressed(egui::Key::OpenBracket)) {
                self.adjust_subtitle_delay(-0.1);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::CloseBracket)) {
                self.adjust_subtitle_delay(0.1);
            }
        }
        // `{` / `}` (Shift + [ / ]): audio delay −/+ 0.1 s.
        if ctx.input(|i| i.modifiers.shift && i.key_pressed(egui::Key::OpenBracket)) {
            self.adjust_audio_delay(-0.1);
        }
        if ctx.input(|i| i.modifiers.shift && i.key_pressed(egui::Key::CloseBracket)) {
            self.adjust_audio_delay(0.1);
        }
        // Home/End: start / end of the current item (End only when the
        // duration is known; seeking to an unknown "end" is meaningless).
        if ctx.input(|i| i.key_pressed(egui::Key::Home)) {
            if let Err(e) = self.seek_to(0.0) {
                self.status = format!("Seek error: {e}");
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::End)) && total > 0.0 {
            if let Err(e) = self.seek_to(total) {
                self.status = format!("Seek error: {e}");
            }
        }
    }

    /// Shift the subtitle timing by `delta` seconds (snapped to 0.1 s,
    /// clamped to ±60 s). Positive values show subtitles later.
    fn adjust_subtitle_delay(&mut self, delta: f64) {
        let next = (self.sub_delay_secs + delta).clamp(-60.0, 60.0);
        let rounded = (next * 10.0).round() / 10.0;
        self.sub_delay_secs = if rounded == 0.0 { 0.0 } else { rounded };
        self.status = format!("Subtitle delay {:+.1} s", self.sub_delay_secs);
    }

    /// Shift the audio timing by `delta` seconds (snapped to 0.1 s,
    /// clamped to ±60 s). Positive values delay audio relative to video.
    /// Applied as a seek offset on the audio sidecar.
    fn adjust_audio_delay(&mut self, delta: f64) {
        let next = (self.audio_delay_secs + delta).clamp(-60.0, 60.0);
        let rounded = (next * 10.0).round() / 10.0;
        self.audio_delay_secs = if rounded == 0.0 { 0.0 } else { rounded };
        // Re-open audio at the adjusted offset so the new delay takes effect
        // immediately without restarting video. Compute the seek target before
        // the mutable borrow of `self.audio`.
        let (_t, target) = {
            let t = self.elapsed_secs();
            let target = self.audio_seek_target(t);
            (t, target)
        };
        if let Some(audio) = self.audio.as_mut() {
            let _ = audio.seek_to_at_speed(target, self.speed);
        }
        self.status = format!("Audio delay {:+.1} s", self.audio_delay_secs);
    }

    /// Seek target for the audio sidecar, adjusted by the current audio delay.
    /// A positive delay means audio runs late, so we start the sidecar earlier
    /// (clamped at 0) to bring it back into sync with video.
    fn audio_seek_target(&self, t: f64) -> f64 {
        (t - self.audio_delay_secs).max(0.0)
    }

    /// Toggle mute, remembering the pre-mute level for unmute. Shared by the
    /// `M` shortcut and the volume icon button (which previously was a
    /// passive label despite the docs saying it muted).
    fn toggle_mute(&mut self) {
        if self.muted {
            self.muted = false;
            self.set_volume(self.volume_before_mute);
        } else {
            self.volume_before_mute = self.volume;
            self.muted = true;
            if let Some(audio) = self.audio.as_mut() {
                audio.set_volume(0.0);
            }
        }
    }

    /// Persist the current volume level in the library settings table.
    fn save_volume_setting(&mut self) {
        if let Some(lib) = self.library.as_mut() {
            let _ = lib.set_setting("volume", &format!("{:.3}", self.volume));
        }
    }

    /// Set the output volume, clearing mute, and push it to the live sink.
    /// (Callers using discrete controls — keys, slider release — persist it
    /// via [`App::save_volume_setting`].)
    fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        self.muted = false;
        if let Some(audio) = self.audio.as_mut() {
            audio.set_volume(self.volume);
        }
    }

    /// Relaunch the video sidecar with software decoding from the current
    /// session anchor. Used when a hardware-decoder session ended (or stalled)
    /// without producing a single frame. Returns whether a decoder is live.
    fn retry_decoder_software(&mut self) -> bool {
        let Some(info) = self.info.clone() else {
            return false;
        };
        let Some(bin) = decode::resolve() else {
            return false;
        };
        match VideoDecoder::open(
            &info.path,
            &bin,
            info.width,
            info.height,
            info.fps,
            Some(self.anchor),
            None,
            self.speed,
        ) {
            Ok(dec) => {
                if let Some(mut old) = self.decoder.take() {
                    old.stop();
                }
                self.decoder = Some(dec);
                self.clock = Some(Instant::now());
                self.shown = 0;
                self.status = "Hardware decoding unavailable — using software decode.".into();
                true
            }
            Err(_) => {
                // Stop the dead hardware decoder so the failed fallback is
                // not retried on every repaint.
                if let Some(mut old) = self.decoder.take() {
                    old.stop();
                }
                false
            }
        }
    }

    /// Upload one decoded frame into the GPU texture (loading it on first use).
    fn upload_frame(&mut self, ctx: &egui::Context, frame: &VideoFrame) {
        let image = egui::ColorImage::from_rgb(
            [frame.width as usize, frame.height as usize],
            &frame.rgb,
        );
        let options = egui::TextureOptions::LINEAR;
        match &mut self.texture {
            Some(tex) => tex.set(image, options),
            None => self.texture = Some(ctx.load_texture("oxide-video", image, options)),
        }
    }

    /// Advance playback: consume frames as the schedule dictates.
    fn step_playback(&mut self, ctx: &egui::Context) {
        if !self.playing || self.ended {
            return;
        }
        // Periodically persist the playback position so a crash or forced
        // close still resumes near where the viewer was.
        if self.last_progress_save.elapsed() >= Duration::from_secs(5) {
            self.save_current_progress();
        }

        // Audio-only playback: the audio clock drives the timeline; just poll
        // for the end of the stream and keep repainting the time readout.
        // Gapless: near the end, queue the successor in the same sink; when
        // the current source exhausts the mixer hands over seamlessly and
        // we just swap the UI session to match.
        if self.decoder.is_none() {
            let mut transitioned = false;
            if let Some(audio) = self.audio.as_mut() {
                transitioned = audio.poll_gapless_transition();
            }
            if transitioned {
                self.complete_gapless_transition();
                ctx.request_repaint_after(Duration::from_millis(50));
                return;
            }
            // A queued successor that never takes over (current source
            // somehow not ending) must not wedge end-of-track handling:
            // after a grace period, abandon it and finish normally.
            let pending_secs = self
                .audio
                .as_ref()
                .and_then(|a| a.gapless_pending_secs());
            if self.gapless_pending.is_some() && pending_secs.is_some_and(|s| s > 2.0) {
                self.gapless_pending = None;
                self.finish_playback(ctx);
                return;
            }
            // Preload window: last few seconds of the track.
            if self.gapless_pending.is_none() && !self.gapless_attempted {
                if let Some(audio) = self.audio.as_ref() {
                    let total = self
                        .info
                        .as_ref()
                        .and_then(|i| i.duration)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0);
                    if total > 0.0 && total - audio.position() <= GAPLESS_PRELOAD_SECS {
                        self.try_start_gapless();
                    }
                }
            }
            let mut done = false;
            if let Some(audio) = self.audio.as_ref() {
                let total = self
                    .info
                    .as_ref()
                    .and_then(|i| i.duration)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                // While a successor is queued, "at the end" is not done:
                // the promotion above flips tracking first (same-frame
                // check). The sink also can't be empty with a successor in it.
                done = self.gapless_pending.is_none()
                    && ((total > 0.0 && audio.position() >= total - 0.02)
                        || audio.is_finished());
            }
            if done {
                self.finish_playback(ctx);
                return;
            }
            ctx.request_repaint_after(Duration::from_millis(50));
            return;
        }

        let now = self.elapsed_secs();
        let frame_secs = self.frame_dur.as_secs_f64();
        // Seconds since the *current* decoder session started. Pacing is
        // relative to this, not to the absolute position: after a seek the
        // decoder restarts at frame 0 while `now` is already `anchor + dt`.
        // With audio present `now` comes from the audio (master) clock, so
        // this also absorbs any video-startup latency as a one-off drop of
        // stale frames instead of a permanent A/V offset.
        let session = (now - self.anchor).max(0.0);
        // Frame *count* that should be on screen by now: frame 0 at t=0,
        // frame 1 at t=frame_dur, … so `frames_due + 1`. Crucially this is
        // NOT forced to `shown + 1`: egui repaints for unrelated reasons
        // (mouse, resize, vsync wakeups), and forcing a fresh frame on
        // every repaint displayed frames at repaint cadence — early,
        // then starved, then burst — instead of at the media's rate.
        let target = (frames_due(session, frame_secs) + 1).max(self.shown);

        // Collect frames due this tick into a local buffer first, so the decoder
        // borrow is released before we touch `self` for texture uploads.
        let mut due: Vec<VideoFrame> = Vec::new();
        let first_frame_ever = self.shown == 0;
        {
            let Some(dec) = self.decoder.as_mut() else {
                return;
            };
            while self.shown < target {
                match dec.try_recv_frame() {
                    Some(frame) => {
                        self.shown += 1;
                        due.push(frame);
                    }
                    // Decoder hasn't produced a frame yet; retry on the next tick.
                    None => break,
                }
            }
        }

        // Silent-video fallback clock: it started at open()/seek(), before
        // the decoder produced anything, so early frames would be "due" in
        // a burst and pacing would sit permanently ahead. Re-anchor it on
        // the first displayed frame (aligned to that frame's index).
        if first_frame_ever && !due.is_empty() && self.audio.is_none() {
            self.paused_at = self.anchor + (self.shown.saturating_sub(1) as f64) * frame_secs;
            self.clock = Some(Instant::now());
        }

        // Only the newest due frame is worth uploading: when catching up,
        // superseded frames are dropped instead of each costing a full
        // RGB→RGBA conversion + GPU upload of the whole picture.
        if let Some(frame) = due.last() {
            self.upload_frame(ctx, frame);
        }

        // Hardware-decoder fallback: a `-hwaccel` session that produced no
        // frames at all (ended or stalled) is relaunched in software.
        let hw_failed = match &self.decoder {
            Some(dec) => {
                dec.uses_hwaccel()
                    && dec.frames_emitted() == 0
                    && (dec.is_finished() || session > 4.0)
            }
            None => false,
        };
        if hw_failed && self.retry_decoder_software() {
            ctx.request_repaint();
            return;
        }

        let finished = match &self.decoder {
            Some(dec) => dec.is_finished(),
            None => return,
        };
        if finished {
            self.finish_playback(ctx);
            return;
        }

        // Dead-audio guard: if the audio sidecar/sink ran dry well before
        // the end of the file, `elapsed_secs` (mastered by the audio clock)
        // would freeze and video pacing with it — a frozen picture that
        // never ends. Drop the dead player and fall back to the wall clock,
        // re-anchored at the frame currently on screen.
        if !self.ended {
            let total = self
                .info
                .as_ref()
                .and_then(|i| i.duration)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let died = self
                .audio
                .as_ref()
                .is_some_and(|a| audio_died_early(a.is_finished(), a.position(), total));
            if died {
                if let Some(mut audio) = self.audio.take() {
                    audio.stop();
                }
                self.paused_at =
                    self.anchor + (self.shown.saturating_sub(1) as f64) * frame_secs;
                self.clock = Some(Instant::now());
                self.status = "Audio stream ended early — continuing silent.".into();
            }
        }

        // Wake up in time for the next frame boundary of this session. When
        // starved (no frame ready) poll a little less eagerly than 1ms so the
        // UI thread doesn't spin against a busy decoder.
        let next_boundary = (target as f64) * frame_secs;
        let mut until_next = (next_boundary - session).max(0.001);
        if due.is_empty() && !self.ended {
            until_next = until_next.max(0.005);
        }
        ctx.request_repaint_after(Duration::from_secs_f64(until_next));
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.last_ctx = ctx.clone();
        // F11 toggles fullscreen, Esc leaves it (while playing back).
        if ctx.input(|i| i.key_pressed(egui::Key::F11)) {
            self.toggle_fullscreen(ctx);
        } else if self.fullscreen && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.set_fullscreen(ctx, false);
        }
        self.player_shortcuts(ctx);
        // Ctrl+O opens a file picker anywhere; Ctrl+F focuses library
        // search while browsing. Command-key combos are honoured even
        // while a text field has keyboard focus (browser convention).
        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::O)) {
            self.pick_and_open_file(ctx);
        }
        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F))
            && matches!(self.surface, Surface::Idle)
        {
            self.search_focus_pending = true;
        }
        // `/` focuses the library search (browser-style) when browsing.
        if !ctx.wants_keyboard_input()
            && matches!(self.surface, Surface::Idle)
            && ctx.input(|i| i.key_pressed(egui::Key::Slash))
        {
            self.search_focus_pending = true;
        }
        self.handle_dropped_files(ctx);
        // Pick up background-decoded poster thumbnails and upload any that
        // arrived before painting the library this frame.
        self.step_posters(ctx);
        self.drive_playback_posters();
        let dragging_file = ctx.input(|i| !i.raw.hovered_files.is_empty());

        // Pointer activity drives fullscreen auto-hide: any movement
        // counts, then the bar/cursor fade 2.5 s after the last movement.
        let hover_pos = ctx.input(|i| i.pointer.hover_pos());
        if hover_pos.is_some() && hover_pos != self.last_pointer_pos {
            self.last_pointer_pos = hover_pos;
            self.last_activity = Instant::now();
        }
        let idle = self.last_activity.elapsed() > Duration::from_millis(2500);

        // A lone click on the picture (no second click within 250 ms)
        // toggles pause; the double-click case is handled in `central`.
        if let Some(at) = self.pending_click_at {
            if at.elapsed() > Duration::from_millis(250) {
                self.pending_click_at = None;
                self.toggle_play();
            } else {
                ctx.request_repaint_after(Duration::from_millis(260));
            }
        }

        let playing_surface = matches!(self.surface, Surface::Video | Surface::Audio);
        if self.fullscreen && playing_surface {
            // Cinema mode: only the transport bar, no top bar — and the
            // bar itself (plus cursor) hides after 2.5 s idle. The hidden
            // bar's height is reserved so the picture doesn't resize when
            // the bar fades in/out on mouse movement.
            if idle {
                ctx.set_cursor_icon(egui::CursorIcon::None);
                egui::TopBottomPanel::bottom("bottom_bar")
                    .exact_height(TRANSPORT_BAR_H)
                    .frame(egui::Frame::none().fill(BG_PANEL))
                    .show(ctx, |_| {});
            } else {
                self.bottom_bar(ctx);
            }
        } else {
            if self.fullscreen {
                // Stopped back to the library: leave fullscreen.
                self.set_fullscreen(ctx, false);
            }
            self.top_bar(ctx);
            self.bottom_bar(ctx);
        }
        self.central(ctx);
        self.step_playback(ctx);
        // Apply background scrape/scan results, then draw windows on top.
        self.step_scraper(ctx);
        self.step_scan();
        self.scraper_window(ctx);
        self.confirm_remove_window(ctx);

        // "Drop to play" overlay while a file is being dragged over the window.
        if dragging_file {
            let screen = ctx.input(|i| i.screen_rect);
            if screen.width() > 0.0 && screen.height() > 0.0 {
                let painter = ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Foreground,
                    egui::Id::new("drop_overlay"),
                ));
                painter.rect_filled(screen, Rounding::ZERO, Color32::from_black_alpha(170));
                let inset = screen.shrink(18.0);
                let r = Rounding::same(18.0);
                painter.rect_filled(
                    inset,
                    r,
                    Color32::from_rgba_unmultiplied(21, 24, 35, 238),
                );
                painter.rect_stroke(inset, r, Stroke::new(2.5_f32, ACCENT));
                painter.rect_stroke(
                    inset.shrink(6.0),
                    Rounding::same(14.0),
                    Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(108, 124, 255, 90)),
                );
                let center = screen.center();
                let icon_c = center - vec2(0.0, 46.0);
                painter.circle_filled(
                    icon_c,
                    38.0,
                    Color32::from_rgba_unmultiplied(108, 124, 255, 42),
                );
                painter.circle_stroke(icon_c, 38.0, Stroke::new(1.5_f32, ACCENT));
                paint_icon(
                    &painter,
                    Icon::Play,
                    Rect::from_center_size(icon_c + vec2(2.0, 0.0), vec2(38.0, 38.0)),
                    ACCENT_LIGHT,
                );
                painter.text(
                    center + vec2(0.0, 22.0),
                    Align2::CENTER_CENTER,
                    "Drop to play",
                    FontId::proportional(22.0),
                    TEXT,
                );
                painter.text(
                    center + vec2(0.0, 50.0),
                    Align2::CENTER_CENTER,
                    "Media files open right away · folders are scanned into your library",
                    FontId::proportional(12.5),
                    TEXT_DIM,
                );
            }
        }

        // Keep the OS window title in sync with what is playing.
        let desired_title = window_title_for(self.info.as_ref());
        if desired_title != self.window_title {
            self.window_title = desired_title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(desired_title));
        }
    }

    /// Graceful close (window X / quit): flush the exact playback position
    /// instead of losing up to a whole 5-second save interval. (A hard
    /// crash still relies on the periodic saves in `step_playback`.)
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_current_progress();
        self.save_volume_setting();
        if let Some(mut dec) = self.decoder.take() {
            dec.stop();
        }
        if let Some(mut audio) = self.audio.take() {
            audio.stop();
        }
    }
}

/// Reveal `path` in the OS file manager, selected.
#[cfg(windows)]
fn reveal_in_explorer(path: &Path) {
    let _ = std::process::Command::new("explorer")
        .arg("/select,")
        .arg(path)
        .spawn();
}

/// Reveal `path` in the OS file manager (non-Windows fallback).
#[cfg(not(windows))]
fn reveal_in_explorer(path: &Path) {
    let dir = path.parent().unwrap_or(path);
    let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
}

/// OS window title for the current playback state.
fn window_title_for(info: Option<&MediaInfo>) -> String {
    match info {
        Some(info) => {
            let name = info
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| info.path.display().to_string());
            format!("Oxide — {name}")
        }
        None => "Oxide".to_string(),
    }
}

/// Environment variable value, trimmed; `None` when unset or empty.
fn nonempty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

impl App {
    fn top_bar(&mut self, ctx: &egui::Context) {
        let screen_w = ctx.input(|i| i.screen_rect.width());
        // Below this width the file actions collapse to icon-only buttons so
        // the path field and the status readout keep usable space.
        let compact = screen_w < 960.0;
        egui::TopBottomPanel::top("top_bar")
            .exact_height(58.0)
            .frame(
                egui::Frame::none()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(16.0, 12.0)),
            )
            .show(ctx, |ui| {
                let clip = ui.clip_rect();
                ui.painter().hline(
                    clip.x_range(),
                    clip.bottom() - 0.5,
                    Stroke::new(1.0_f32, BORDER),
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    // Brand mark + wordmark.
                    let (mark_rect, _) =
                        ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
                    paint_brand_mark(ui.painter(), mark_rect);
                    ui.add_space(1.0);
                    ui.label(RichText::new("Oxide").size(17.0).strong().color(TEXT));
                    ui.add_space(2.0);
                    let (sep, _) = ui.allocate_exact_size(vec2(1.0, 20.0), Sense::hover());
                    ui.painter().rect_filled(sep, Rounding::ZERO, BORDER);
                    ui.add_space(2.0);

                    // Path field flexes with the window.
                    let path_w = ((screen_w - 620.0) * 0.45 + 140.0).clamp(150.0, 330.0);
                    let path_hint = if compact {
                        "Open media file…"
                    } else {
                        "Open media file… (or drop one here)"
                    };
                    let input = text_input(
                        ui,
                        "path-input",
                        &mut self.path_input,
                        path_hint,
                        path_w,
                        Some(Icon::Film),
                        false,
                        true,
                        false,
                    );
                    if input.clear_clicked {
                        self.path_input.clear();
                    }
                    let open_resp = button(ui, "Open", Some(Icon::Play), BtnKind::Primary, true);
                    if open_resp.clicked() || input.submitted {
                        let path = clean_path_input(&self.path_input).to_string();
                        if !path.is_empty() {
                            self.open(ctx, Path::new(&path));
                        }
                    }
                    open_resp.on_hover_text("Play the file named above");

                    let browse_resp = if compact {
                        icon_button(ui, Icon::Folder, 34.0, BtnKind::Secondary, true)
                    } else {
                        button(ui, "Browse…", Some(Icon::Folder), BtnKind::Secondary, true)
                    };
                    if browse_resp.clicked() {
                        self.pick_and_open_file(ctx);
                    }
                    browse_resp
                        .on_hover_text("Play a media file… (or drop one onto the window)");

                    let scanning = self.scan_job.is_some();
                    let scan_resp = if compact {
                        icon_button(
                            ui,
                            Icon::FolderPlus,
                            34.0,
                            BtnKind::Secondary,
                            !scanning,
                        )
                    } else {
                        button(
                            ui,
                            "Scan folder…",
                            Some(Icon::FolderPlus),
                            BtnKind::Secondary,
                            !scanning,
                        )
                    };
                    if scan_resp.clicked() {
                        self.scan_folder_dialog();
                    }
                    scan_resp.on_hover_text(
                        "Scan a folder's media files into the library (runs in the background)",
                    );

                    let can_rescan = !self.folders.is_empty();
                    let rescan_resp = if compact {
                        icon_button(
                            ui,
                            Icon::Refresh,
                            34.0,
                            BtnKind::Secondary,
                            !scanning && can_rescan,
                        )
                    } else {
                        button(
                            ui,
                            "Rescan",
                            Some(Icon::Refresh),
                            BtnKind::Secondary,
                            !scanning && can_rescan,
                        )
                    };
                    if rescan_resp.clicked() {
                        self.rescan_library();
                    }
                    rescan_resp.on_hover_text(
                        "Re-probe every scanned folder and drop missing files",
                    );

                    // Right-aligned status / scan progress.
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if scanning {
                            if let Some(job) = self.scan_job.as_mut() {
                                let cancel_clicked =
                                    button(ui, "Cancel", None, BtnKind::DangerGhost, true)
                                        .clicked();
                                if !job.current.is_empty() {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&job.current)
                                                .size(11.0)
                                                .color(TEXT_MUTED),
                                        )
                                        .truncate(),
                                    );
                                }
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "{} · {}",
                                            job.label.trim_end_matches('…'),
                                            job.found
                                        ))
                                        .size(12.0)
                                        .color(TEXT_DIM),
                                    )
                                    .truncate(),
                                );
                                ui.add(
                                    egui::Spinner::new().size(14.0).color(ACCENT_LIGHT),
                                );
                                if cancel_clicked {
                                    job.cancel.store(true, Ordering::Relaxed);
                                }
                            }
                        } else {
                            let empty = self.status.is_empty();
                            let is_error = status_is_error(&self.status);
                            let status_text = if empty {
                                "Ready".to_string()
                            } else {
                                self.status.clone()
                            };
                            let color = if is_error {
                                DANGER
                            } else if empty {
                                TEXT_MUTED
                            } else {
                                TEXT_DIM
                            };
                            let display = format!("• {status_text}");
                            let status_resp = ui.add(
                                egui::Label::new(RichText::new(display).size(11.5).color(color))
                                    .truncate(),
                            );
                            status_resp.on_hover_text(status_text);
                        }
                    });
                });
            });
    }

    fn bottom_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("bottom_bar")
            .exact_height(TRANSPORT_BAR_H)
            .frame(
                egui::Frame::none()
                    .fill(BG_PANEL)
                    .inner_margin(Margin::symmetric(16.0, 11.0)),
            )
            .show(ctx, |ui| {
                let clip = ui.clip_rect();
                ui.painter().hline(
                    clip.x_range(),
                    clip.top() + 0.5,
                    Stroke::new(1.0_f32, BORDER),
                );
                let has_media = self.info.is_some();
                let total = self
                    .info
                    .as_ref()
                    .and_then(|i| i.duration.map(|d| d.as_secs_f64()))
                    .unwrap_or(0.0);

                // ----- Timeline row: elapsed | seek bar | total | format -----
                let elapsed_live = self.elapsed_secs();
                let shown_pos = self.scrub_pos.unwrap_or(elapsed_live);
                let fmt_text = match &self.info {
                    Some(info) if info.has_video && info.width > 0 => {
                        Some(format!("{}×{} · {:.2} fps", info.width, info.height, info.fps))
                    }
                    Some(info) => Some(format!(
                        "{} Hz · {} ch",
                        info.audio_sample_rate, info.audio_channels
                    )),
                    None => Some("No media".to_string()),
                };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let row_w = ui.available_width();
                    let pill_w = fmt_text
                        .as_ref()
                        .map(|t| {
                            ui.painter()
                                .layout_no_wrap(
                                    t.clone(),
                                    FontId::proportional(11.0),
                                    Color32::WHITE,
                                )
                                .size()
                                .x
                                + 16.0
                                + 8.0
                        })
                        .unwrap_or(0.0);
                    let slider_w = (row_w - 48.0 - 48.0 - pill_w - 24.0 - 4.0).max(120.0);
                    ui.allocate_ui_with_layout(
                        vec2(48.0, 30.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            let color = if self.scrub_pos.is_some() {
                                ACCENT_LIGHT
                            } else {
                                TEXT
                            };
                            ui.label(
                                RichText::new(fmt_secs(shown_pos))
                                    .monospace()
                                    .size(11.5)
                                    .color(color),
                            );
                        },
                    );
                    if total > 0.0 && has_media {
                        let mut pos = shown_pos.clamp(0.0, total);
                        let res = slider_widget(
                            ui,
                            &mut pos,
                            0.0,
                            total,
                            slider_w,
                            true,
                            ACCENT,
                            true,
                        );
                        let elapsed = self.elapsed_secs();
                        if let Some(target) = scrub_commit(
                            &mut self.scrub_pos,
                            pos,
                            elapsed,
                            res.dragging,
                            res.changed,
                            res.response.has_focus(),
                            res.released,
                        ) {
                            if let Err(e) = self.seek_to(target) {
                                self.status = format!("Seek error: {e}");
                            }
                        }
                    } else {
                        let mut dummy = 0.0;
                        slider_widget(
                            ui,
                            &mut dummy,
                            0.0,
                            1.0,
                            slider_w,
                            false,
                            ACCENT,
                            false,
                        );
                    }
                    ui.allocate_ui_with_layout(
                        vec2(48.0, 30.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.label(
                                RichText::new(fmt_secs(total))
                                    .monospace()
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some(fmt) = &fmt_text {
                            let color = if has_media { TEXT_DIM } else { TEXT_MUTED };
                            pill(ui, fmt, SURFACE, color, Some(BORDER));
                        }
                    });
                });

                ui.add_space(4.0);

                // ----- Controls row -----
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let play_icon = if self.ended {
                        Icon::Replay
                    } else if self.playing {
                        Icon::Pause
                    } else {
                        Icon::Play
                    };
                    let play_tip = if self.ended {
                        "Replay from the start (K)"
                    } else if self.playing {
                        "Pause (K)"
                    } else {
                        "Play (K)"
                    };
                    let prev_resp = icon_button(ui, Icon::Prev, 34.0, BtnKind::Secondary, has_media);
                    if prev_resp.clicked() {
                        self.play_prev(ctx);
                    }
                    prev_resp.on_hover_text("Previous (P; restarts the current item after 3 s)");

                    let play_resp = circle_icon_button(ui, play_icon, 38.0, true, has_media);
                    if play_resp.clicked() {
                        self.toggle_play();
                    }
                    play_resp.on_hover_text(play_tip);

                    let next_enabled = has_media
                        && (self.queue_pos + 1 < self.queue.len()
                            || (self.repeat_mode == RepeatMode::All && !self.queue.is_empty()));
                    let next_resp =
                        icon_button(ui, Icon::Next, 34.0, BtnKind::Secondary, next_enabled);
                    if next_resp.clicked() {
                        self.play_next(ctx);
                    }
                    next_resp.on_hover_text(if next_enabled {
                        "Next (N)"
                    } else {
                        "Next — end of queue"
                    });

                    let stop_resp =
                        icon_button(ui, Icon::Stop, 34.0, BtnKind::Secondary, has_media);
                    if stop_resp.clicked() {
                        self.stop_from_user();
                        self.status = "Stopped.".into();
                    }
                    stop_resp.on_hover_text("Stop and return to the library");

                    let fs_icon = if self.fullscreen {
                        Icon::ExitFullscreen
                    } else {
                        Icon::Fullscreen
                    };
                    let fs_resp = icon_button(ui, fs_icon, 34.0, BtnKind::Secondary, has_media);
                    if fs_resp.clicked() {
                        self.toggle_fullscreen(ctx);
                    }
                    fs_resp.on_hover_text(if self.fullscreen {
                        "Exit fullscreen (F11; Esc exits)"
                    } else {
                        "Fullscreen (F11)"
                    });

                    // Playback speed: click cycles the presets
                    // (0.5× → 0.75× → 1× → 1.25× → 1.5× → 2×). Audio keeps
                    // its pitch (atempo); the rate persists across sessions.
                    let speed_resp = button(
                        ui,
                        &speed_label(self.speed),
                        None,
                        if (self.speed - 1.0).abs() > f64::EPSILON {
                            BtnKind::Toggle(true)
                        } else {
                            BtnKind::Secondary
                        },
                        has_media,
                    );
                    if speed_resp.clicked() {
                        self.cycle_speed();
                    }
                    speed_resp.on_hover_text("Playback speed — click to cycle");

                    let shuffle_resp = icon_button(
                        ui,
                        Icon::Shuffle,
                        34.0,
                        BtnKind::Toggle(self.shuffle),
                        true,
                    );
                    if shuffle_resp.clicked() {
                        self.toggle_shuffle();
                    }
                    shuffle_resp.on_hover_text(if self.shuffle {
                        "Shuffle on — click for queue order"
                    } else {
                        "Shuffle queue"
                    });

                    let repeat_resp = icon_button(
                        ui,
                        Icon::Repeat,
                        34.0,
                        BtnKind::Toggle(self.repeat_mode != RepeatMode::Off),
                        true,
                    );
                    if repeat_resp.clicked() {
                        self.repeat_mode = self.repeat_mode.next();
                        self.status = format!("{}: {}.", self.repeat_mode.label(), match self.repeat_mode {
                            RepeatMode::Off => "off",
                            RepeatMode::All => "whole queue",
                            RepeatMode::One => "this item",
                        });
                    }
                    repeat_resp.on_hover_text(format!(
                        "{} — click to change (off → all → one)",
                        self.repeat_mode.label()
                    ));

                    let (sep, _) = ui.allocate_exact_size(vec2(1.0, 22.0), Sense::hover());
                    ui.painter().rect_filled(sep, Rounding::ZERO, BORDER);

                    // Subtitle track: sidecars next to the file + manual picker.
                    let selected_text = if self.sub_selected == 0 {
                        "None".to_string()
                    } else {
                        match self.sub_tracks.get(self.sub_selected - 1) {
                            Some(t) => ellipsize(&t.label, 26),
                            None => "None".to_string(),
                        }
                    };
                    let prev_selected = self.sub_selected;
                    let mut pick_new = false;
                    let subs_enabled = self.info.is_some();
                    ui.add_enabled_ui(subs_enabled, |ui| {
                        let (cc_rect, _) =
                            ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        paint_icon(ui.painter(), Icon::Cc, cc_rect, TEXT_MUTED);
                        egui::ComboBox::from_id_salt("subtitle_picker")
                            .selected_text(RichText::new(selected_text).size(12.0))
                            .width(150.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.sub_selected, 0, "None");
                                for (i, track) in self.sub_tracks.iter().enumerate() {
                                    ui.selectable_value(
                                        &mut self.sub_selected,
                                        i + 1,
                                        &track.label,
                                    );
                                }
                                ui.separator();
                                if ui.button("Load subtitle file…").clicked() {
                                    pick_new = true;
                                }
                            });
                    });
                    if pick_new {
                        self.pick_subtitle_file();
                    } else if self.sub_selected != prev_selected {
                        self.load_selected_subtitles();
                    }

                    // Subtitle timing offset (shown while a track is active).
                    if self.sub_selected != 0 {
                        let minus = icon_button(ui, Icon::Minus, 26.0, BtnKind::Ghost, true);
                        if minus
                            .on_hover_text("Subtitles 0.1 s earlier ( [ )")
                            .clicked()
                        {
                            self.adjust_subtitle_delay(-0.1);
                        }
                        let delay_color = if self.sub_delay_secs == 0.0 {
                            TEXT_MUTED
                        } else {
                            ACCENT_LIGHT
                        };
                        ui.label(
                            RichText::new(format!("{:+.1}s", self.sub_delay_secs))
                                .monospace()
                                .size(11.0)
                                .color(delay_color),
                        )
                        .on_hover_text("Subtitle delay ( [ / ] )");
                        let plus = icon_button(ui, Icon::Plus, 26.0, BtnKind::Ghost, true);
                        if plus.on_hover_text("Subtitles 0.1 s later ( ] )").clicked() {
                            self.adjust_subtitle_delay(0.1);
                        }

                        // Audio delay (shown while audio is present).
                        if self.audio.is_some() {
                            let (ad_rect, _) =
                                ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                            paint_icon(ui.painter(), Icon::Music, ad_rect, TEXT_MUTED);
                            let a_minus = icon_button(ui, Icon::Minus, 26.0, BtnKind::Ghost, true);
                            if a_minus
                                .on_hover_text("Audio 0.1 s earlier ( { )")
                                .clicked()
                            {
                                self.adjust_audio_delay(-0.1);
                            }
                            let a_delay_color = if self.audio_delay_secs == 0.0 {
                                TEXT_MUTED
                            } else {
                                ACCENT_LIGHT
                            };
                            ui.label(
                                RichText::new(format!("{:+.1}s", self.audio_delay_secs))
                                    .monospace()
                                    .size(11.0)
                                    .color(a_delay_color),
                            )
                            .on_hover_text("Audio delay ( { / } )");
                            let a_plus = icon_button(ui, Icon::Plus, 26.0, BtnKind::Ghost, true);
                            if a_plus.on_hover_text("Audio 0.1 s later ( } )").clicked() {
                                self.adjust_audio_delay(0.1);
                            }
                        }
                    }

                    // Audio track selector (only for multi-audio files).
                    let audio_track_count = self
                        .info
                        .as_ref()
                        .map(|i| i.audio_tracks.len())
                        .unwrap_or(0);
                    if audio_track_count > 1 {
                        let audio_selected_text = self
                            .info
                            .as_ref()
                            .and_then(|i| i.audio_tracks.get(self.audio_track_sel))
                            .map(|t| t.short_label(self.audio_track_sel))
                            .unwrap_or_default();
                        let prev_audio = self.audio_track_sel;
                        let (music_rect, _) =
                            ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        paint_icon(ui.painter(), Icon::Music, music_rect, TEXT_MUTED);
                        if let Some(info) = &self.info {
                            egui::ComboBox::from_id_salt("audio_picker")
                                .selected_text(RichText::new(audio_selected_text).size(12.0))
                                .width(150.0)
                                .show_ui(ui, |ui| {
                                    for (i, track) in info.audio_tracks.iter().enumerate() {
                                        ui.selectable_value(
                                            &mut self.audio_track_sel,
                                            i,
                                            track.label(i),
                                        );
                                    }
                                });
                        }
                        if self.audio_track_sel != prev_audio {
                            let chosen = self
                                .info
                                .as_ref()
                                .and_then(|i| i.audio_tracks.get(self.audio_track_sel))
                                .map(|t| (t.index, t.label(self.audio_track_sel)));
                            if let (Some(audio), Some((index, label))) =
                                (self.audio.as_mut(), chosen)
                            {
                                match audio.set_track(Some(index)) {
                                    Ok(()) => {
                                        // The switch respawned audio and
                                        // discarded any gapless successor.
                                        self.gapless_pending = None;
                                        self.gapless_attempted = false;
                                        self.status = format!("Audio: {label}");
                                    }
                                    Err(e) => {
                                        // Keep the picker honestly showing
                                        // the track that is actually playing.
                                        self.audio_track_sel = prev_audio;
                                        self.status = format!("Audio track failed: {e}");
                                    }
                                }
                            }
                        }
                    }

                    // Volume: mute button + live slider on the audio sink
                    // (level kept across files and sessions).
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(
                            RichText::new(format!("{:.0}%", self.volume * 100.0))
                                .monospace()
                                .size(11.0)
                                .color(TEXT_MUTED),
                        );
                        let mut vol = self.volume as f64;
                        let vol_res = slider_widget(
                            ui,
                            &mut vol,
                            0.0,
                            1.0,
                            86.0,
                            true,
                            ACCENT,
                            false,
                        );
                        if vol_res.changed {
                            self.set_volume(vol as f32);
                        }
                        // Persist on drag/click release and on focus loss
                        // (the keyboard-adjust path never releases a drag).
                        if vol_res.released || vol_res.response.lost_focus() {
                            self.save_volume_setting();
                        }
                        let vol_icon =
                            if self.muted || self.volume <= 0.001 {
                                Icon::Mute
                            } else {
                                Icon::Volume
                            };
                        let mute_resp = icon_button(ui, vol_icon, 32.0, BtnKind::Ghost, true);
                        if mute_resp.clicked() {
                            self.toggle_mute();
                        }
                        mute_resp.on_hover_text(if self.muted {
                            "Unmute (M)"
                        } else {
                            "Mute (M)"
                        });
                    });
                });
            });
    }

    fn central(&mut self, ctx: &egui::Context) {
        let mut toggle_fs = false;
        // Video owns the whole panel in pure black (no letterbox bands);
        // audio and the library sit on the lifted panel tone with padding.
        let frame = match self.surface {
            Surface::Video => egui::Frame::none().fill(Color32::BLACK),
            Surface::Audio | Surface::Idle => egui::Frame::none()
                .fill(BG_PANEL)
                .inner_margin(Margin {
                    left: 20.0,
                    right: 20.0,
                    top: 16.0,
                    bottom: 14.0,
                }),
        };
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            match self.surface {
                Surface::Video => {
                    if let Some(tex) = &self.texture {
                        // Capture the panel area before the picture claims it:
                        // afterwards the cursor sits at the panel's bottom edge.
                        let area = ui.available_rect_before_wrap();
                        let avail = area.size();
                        let [tw, th] = tex.size();
                        let (tw, th) = (tw.max(1) as f32, th.max(1) as f32);
                        // Fit the picture to the panel (up- and downscaling
                        // with the window), preserving aspect. Double-click
                        // toggles fullscreen.
                        let scale = (avail.x / tw).min(avail.y / th).max(0.0);
                        let fitted = egui::vec2(tw * scale, th * scale);
                        let fitted_rect =
                            egui::Rect::from_center_size(area.center(), fitted);
                        // True black behind the picture: the panel fill is
                        // charcoal, which made letterbox bars visible as
                        // grey bands around the video.
                        ui.painter().rect_filled(
                            area,
                            egui::Rounding::same(0.0),
                            egui::Color32::BLACK,
                        );
                        ui.centered_and_justified(|ui| {
                            let resp = ui.add(
                                egui::Image::new(tex)
                                    .fit_to_exact_size(fitted)
                                    .sense(egui::Sense::click()),
                            );
                            // Double-click: fullscreen (and cancel any
                            // pending single-click pause). Single click:
                            // arm the pause toggle; `update` fires it if
                            // no second click lands within 250 ms.
                            if resp.double_clicked() {
                                self.pending_click_at = None;
                                toggle_fs = true;
                            } else if resp.clicked() {
                                self.pending_click_at = Some(Instant::now());
                            }
                            if resp.hovered() {
                                resp.on_hover_text(
                                    "Click: play/pause · Double-click: fullscreen · \
                                     K play/pause · Left/Right seek 10 s · N/P next/previous · F fullscreen",
                                );
                            }
                        });

                        // Subtitle overlay near the bottom of the picture,
                        // sized relative to the picture height so it stays
                        // readable in fullscreen.
                        if let Some(cue) = self.active_cue() {
                            let text = cue.text.clone();
                            let font = (fitted.y * 0.042).clamp(16.0, 52.0);
                            let wrap = (fitted.x * 0.85).max(40.0);
                            let painter = ui.painter();
                            let galley = painter.layout(
                                text,
                                egui::FontId::proportional(font),
                                egui::Color32::WHITE,
                                wrap,
                            );
                            let pad = egui::vec2(font * 0.5, font * 0.3);
                            let size = galley.size() + pad * 2.0;
                            let margin = (fitted.y * 0.035).max(8.0);
                            let bg = egui::Rect::from_center_size(
                                egui::pos2(
                                    fitted_rect.center().x,
                                    fitted_rect.bottom() - size.y / 2.0 - margin,
                                ),
                                size,
                            );
                            let r = Rounding::same(8.0);
                            painter.rect_filled(bg, r, Color32::from_black_alpha(185));
                            painter.rect_stroke(
                                bg,
                                r,
                                Stroke::new(1.0_f32, Color32::from_white_alpha(22)),
                            );
                            painter.galley(bg.min + pad, galley, Color32::WHITE);
                        }

                        // Paused pill at the top of the picture, so a paused
                        // frame is obvious even mid-film (the transport bar
                        // is easy to miss in fullscreen).
                        if !self.playing && !self.ended {
                            let painter = ui.painter();
                            let galley = painter.layout_no_wrap(
                                "Paused".to_string(),
                                FontId::proportional(13.5),
                                Color32::WHITE,
                            );
                            let pad = vec2(14.0, 7.0);
                            let icon_sz = 11.0;
                            let gap = 7.0;
                            let size = vec2(
                                galley.size().x + icon_sz + gap + pad.x * 2.0,
                                (galley.size().y + pad.y * 2.0).max(28.0),
                            );
                            let bg = Rect::from_center_size(
                                pos2(fitted_rect.center().x, fitted_rect.top() + 28.0),
                                size,
                            );
                            let r = Rounding::same(size.y * 0.5);
                            painter.rect_filled(bg, r, Color32::from_black_alpha(175));
                            painter.rect_stroke(
                                bg,
                                r,
                                Stroke::new(1.0_f32, Color32::from_white_alpha(30)),
                            );
                            paint_icon(
                                painter,
                                Icon::Pause,
                                Rect::from_center_size(
                                    pos2(
                                        bg.left() + pad.x + icon_sz / 2.0,
                                        bg.center().y,
                                    ),
                                    vec2(icon_sz, icon_sz),
                                ),
                                Color32::WHITE,
                            );
                            painter.galley(
                                pos2(
                                    bg.left() + pad.x + icon_sz + gap,
                                    bg.center().y - galley.size().y / 2.0,
                                ),
                                galley,
                                Color32::WHITE,
                            );
                        }
                    } else {
                        ui.vertical_centered(|ui| {
                            ui.add_space(ui.available_height() / 2.0);
                            ui.add(egui::Spinner::new().size(30.0).color(ACCENT_LIGHT));
                            ui.add_space(12.0);
                            ui.label(RichText::new("Decoding…").size(13.0).color(TEXT_DIM));
                        });
                    }
                }
                Surface::Audio => {
                    // Poster art if the folder has any, requested and decoded
                    // by the background poster worker (see
                    // `drive_playback_posters`) like library cards; until it
                    // arrives a designed placeholder is shown.
                    let mut poster: Option<egui::TextureHandle> = None;
                    if let Some(path) = self.info.as_ref().map(|i| i.path.clone()) {
                        if let Some(tex) = self.poster_textures.get(&path).cloned() {
                            // Keep the LRU honest: previously this cache entry
                            // was invisible to eviction and leaked one texture
                            // per audio file ever played.
                            self.poster_last_used.insert(path, self.poster_frame);
                            poster = Some(tex);
                        }
                    }

                    // Gather everything the now-playing card shows, then
                    // paint it as one centred composition.
                    let name = self
                        .info
                        .as_ref()
                        .and_then(|i| i.path.file_stem())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let playing_entry = self
                        .info
                        .as_ref()
                        .and_then(|i| self.entries.iter().find(|e| e.path == i.path));
                    let title = playing_entry
                        .map(|e| e.title.clone())
                        .unwrap_or_else(|| name.clone());
                    let entry_for_color = playing_entry.cloned().unwrap_or_else(|| MediaEntry {
                        title: title.clone(),
                        ..MediaEntry::default()
                    });
                    let mut meta_parts: Vec<String> = Vec::new();
                    let mut total = 0.0;
                    if let Some(info) = &self.info {
                        if !info.ext.is_empty() {
                            meta_parts.push(info.ext.to_uppercase());
                        }
                        if info.audio_sample_rate > 0 {
                            meta_parts.push(format!(
                                "{:.1} kHz",
                                info.audio_sample_rate as f32 / 1000.0
                            ));
                        }
                        if info.audio_channels > 0 {
                            meta_parts.push(format!("{} ch", info.audio_channels));
                        }
                        total = info.duration.map(|d| d.as_secs_f64()).unwrap_or(0.0);
                    }
                    if total > 0.0 {
                        meta_parts.push(fmt_secs(total));
                    }
                    let meta_text = meta_parts.join("  ·  ");
                    let area = ui.available_rect_before_wrap();
                    ui.allocate_rect(area, Sense::hover());
                    let elapsed = self.elapsed_secs();
                    let shown = self
                        .scrub_pos
                        .unwrap_or(elapsed)
                        .clamp(0.0, total.max(0.0));
                    let (state_text, state_color) = if self.ended {
                        ("Ended", WARN)
                    } else if self.playing {
                        ("Playing", SUCCESS)
                    } else {
                        ("Paused", ACCENT_LIGHT)
                    };

                    let pad = 28.0;
                    let card_w = (area.width() - 32.0).clamp(300.0, 540.0);
                    let painter = ui.painter();
                    let title_galley = layout_clamped(
                        painter,
                        &title,
                        FontId::proportional(22.0),
                        TEXT,
                        card_w - pad * 2.0,
                        2,
                    );
                    // Vertical budget: shrink the cover on short windows so
                    // the whole card always fits above the transport bar.
                    let fixed_h = pad * 2.0
                        + 18.0 // NOW PLAYING
                        + 6.0
                        + title_galley.size().y
                        + 8.0
                        + 18.0 // meta line
                        + 16.0
                        + 24.0 // state pill
                        + 18.0
                        + 6.0 // progress bar
                        + 8.0
                        + 16.0; // times
                    let cover_max = (card_w - pad * 2.0).min(232.0);
                    let cover = (area.height() - fixed_h).clamp(96.0, cover_max);
                    let card_h = fixed_h + cover;
                    let card = Rect::from_center_size(area.center(), vec2(card_w, card_h));
                    let card_r = Rounding::same(22.0);
                    painter.rect_filled(
                        card.translate(vec2(0.0, 12.0)).expand(2.0),
                        Rounding::same(24.0),
                        Color32::from_black_alpha(95),
                    );
                    painter.rect_filled(card, card_r, SURFACE);
                    painter.rect_stroke(card, card_r, Stroke::new(1.0_f32, BORDER));

                    // Cover art.
                    let cover_rect = Rect::from_center_size(
                        pos2(card.center().x, card.top() + pad + cover / 2.0),
                        vec2(cover, cover),
                    );
                    let cover_r = Rounding::same(16.0);
                    match &poster {
                        Some(tex) => {
                            paint_cover(
                                painter,
                                cover_rect,
                                Some(tex),
                                cover_r,
                                poster_color(&entry_for_color),
                            );
                        }
                        None => {
                            let base = poster_color(&entry_for_color);
                            painter.rect_filled(cover_rect, cover_r, base);
                            painter.circle_filled(
                                cover_rect.center(),
                                cover * 0.28,
                                Color32::from_black_alpha(36),
                            );
                            let disc = Rect::from_center_size(
                                cover_rect.center(),
                                vec2(cover * 0.42, cover * 0.42),
                            );
                            paint_icon(
                                painter,
                                Icon::Music,
                                disc,
                                Color32::from_white_alpha(230),
                            );
                        }
                    }
                    painter.rect_stroke(
                        cover_rect,
                        cover_r,
                        Stroke::new(1.0_f32, Color32::from_white_alpha(24)),
                    );

                    let mut y = cover_rect.bottom() + 18.0;
                    painter.text(
                        pos2(card.center().x, y),
                        Align2::CENTER_TOP,
                        "NOW PLAYING",
                        FontId::proportional(10.0),
                        TEXT_MUTED,
                    );
                    y += 18.0;
                    painter.galley(
                        pos2(card.center().x - title_galley.size().x / 2.0, y),
                        title_galley.clone(),
                        TEXT,
                    );
                    y += title_galley.size().y + 8.0;
                    painter.text(
                        pos2(card.center().x, y),
                        Align2::CENTER_TOP,
                        &meta_text,
                        FontId::proportional(12.0),
                        TEXT_DIM,
                    );
                    y += 18.0 + 16.0;

                    // State pill: coloured dot + label.
                    let state_galley = painter.layout_no_wrap(
                        state_text.to_string(),
                        FontId::proportional(11.5),
                        state_color,
                    );
                    let pill_w = state_galley.size().x + 34.0;
                    let pill_h = 24.0;
                    let pill_bg = Rect::from_center_size(
                        pos2(card.center().x, y + pill_h / 2.0),
                        vec2(pill_w, pill_h),
                    );
                    let pill_r = Rounding::same(pill_h * 0.5);
                    painter.rect_filled(
                        pill_bg,
                        pill_r,
                        Color32::from_rgba_unmultiplied(
                            state_color.r(),
                            state_color.g(),
                            state_color.b(),
                            28,
                        ),
                    );
                    painter.rect_stroke(
                        pill_bg,
                        pill_r,
                        Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(
                                state_color.r(),
                                state_color.g(),
                                state_color.b(),
                                80,
                            ),
                        ),
                    );
                    painter.circle_filled(
                        pos2(pill_bg.left() + 13.0, pill_bg.center().y),
                        3.2,
                        state_color,
                    );
                    painter.galley(
                        pos2(
                            pill_bg.left() + 22.0,
                            pill_bg.center().y - state_galley.size().y / 2.0,
                        ),
                        state_galley,
                        state_color,
                    );
                    y += pill_h + 18.0;

                    // Progress bar + times.
                    let bar_w = (card_w - pad * 2.0).min(380.0);
                    let bar = Rect::from_min_size(
                        pos2(card.center().x - bar_w / 2.0, y),
                        vec2(bar_w, 6.0),
                    );
                    let bar_r = Rounding::same(3.0);
                    painter.rect_filled(bar, bar_r, Color32::from_rgb(38, 43, 60));
                    if total > 0.0 {
                        let frac = (shown / total).clamp(0.0, 1.0) as f32;
                        if frac > 0.0 {
                            let fill_w = (bar_w * frac).max(6.0).min(bar_w);
                            painter.rect_filled(
                                Rect::from_min_size(bar.min, vec2(fill_w, 6.0)),
                                bar_r,
                                ACCENT,
                            );
                            painter.circle_filled(
                                pos2(bar.left() + fill_w, bar.center().y),
                                5.5,
                                Color32::WHITE,
                            );
                        }
                    }
                    y += 6.0 + 8.0;
                    let time_font = FontId::monospace(11.5);
                    painter.text(
                        pos2(bar.left(), y),
                        Align2::LEFT_TOP,
                        fmt_secs(shown),
                        time_font.clone(),
                        TEXT_DIM,
                    );
                    painter.text(
                        pos2(bar.right(), y),
                        Align2::RIGHT_TOP,
                        fmt_secs(total),
                        time_font,
                        TEXT_MUTED,
                    );
                }
                Surface::Idle => self.library_ui(ui),
            }
        });
        if toggle_fs {
            self.toggle_fullscreen(ctx);
        }
    }

    /// Library browser: searchable card grid over every scanned entry.
    fn library_ui(&mut self, ui: &mut egui::Ui) {
        // Apply any poster thumbnails decoded since the last frame (also done
        // in `update`; repeated here so direct renders, like tests, make
        // progress too).
        self.step_posters(ui.ctx());
        if self.entries.is_empty() {
            let avail_h = ui.available_height();
            ui.vertical_centered(|ui| {
                ui.add_space((avail_h / 2.0 - 190.0).max(20.0));
                let (mark_rect, _) = ui.allocate_exact_size(vec2(56.0, 56.0), Sense::hover());
                paint_brand_mark(ui.painter(), mark_rect);
                ui.add_space(10.0);
                ui.label(RichText::new("Oxide").size(28.0).strong().color(TEXT));
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Your library is empty. Scan a folder to add local media.")
                        .size(14.0)
                        .color(TEXT_DIM),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Metadata stays local: NFO sidecars + embedded tags, stored in SQLite.",
                    )
                    .size(11.5)
                    .color(TEXT_MUTED),
                );
                ui.label(
                    RichText::new(
                        "Tip: drop a media file (or folder) anywhere onto the window to play or scan it.",
                    )
                    .size(11.5)
                    .color(TEXT_MUTED),
                );
                ui.add_space(18.0);
                if let Some(job) = self.scan_job.as_mut() {
                    ui.add(egui::Spinner::new().size(22.0).color(ACCENT_LIGHT));
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!(
                            "{} — probing {}{}",
                            job.label,
                            job.found,
                            if job.current.is_empty() {
                                String::new()
                            } else {
                                format!(" file(s), latest: {}", job.current)
                            }
                        ))
                        .size(12.5)
                        .color(TEXT_DIM),
                    );
                    ui.add_space(8.0);
                    if button(ui, "Cancel scan", None, BtnKind::DangerGhost, true).clicked() {
                        job.cancel.store(true, Ordering::Relaxed);
                    }
                } else {
                    ui.allocate_ui_with_layout(
                        vec2(292.0, 34.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if button(
                                ui,
                                "Scan folder…",
                                Some(Icon::FolderPlus),
                                BtnKind::Primary,
                                true,
                            )
                            .clicked()
                            {
                                self.scan_folder_dialog();
                            }
                            let ctx = ui.ctx().clone();
                            if button(
                                ui,
                                "Open media file…",
                                Some(Icon::Play),
                                BtnKind::Secondary,
                                true,
                            )
                            .clicked()
                            {
                                self.pick_and_open_file(&ctx);
                            }
                        },
                    );
                }
            });
            return;
        }

        // Header: heading + counts on the left, search/sort/folders/scrape
        // on the right. Responsive widths keep everything on one row even at
        // the minimum window width.
        let avail_w = ui.available_width();
        let header_needle = self.search.trim().to_lowercase();
        let header_kind = self.kind_filter;
        let header_continue = self.continue_only;
        let visible_count = (0..self.entries.len())
            .filter(|&i| self.entry_visible(i, &header_needle, header_kind, header_continue))
            .count();
        let filtered = !header_needle.is_empty() || header_kind.is_some() || header_continue;
        let n_folders = self.folders.len();
        let count_text = if filtered {
            format!("{} of {}", visible_count, self.entries.len())
        } else {
            format!(
                "{} item{}",
                self.entries.len(),
                if self.entries.len() == 1 { "" } else { "s" }
            )
        };
        let search_w = (avail_w - 540.0).clamp(180.0, 300.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(RichText::new("Library").size(19.0).strong().color(TEXT));
            pill(ui, &count_text, SURFACE_RAISED, TEXT_DIM, Some(BORDER));
            if avail_w >= 860.0 {
                ui.label(
                    RichText::new(format!(
                        "{} folder{}",
                        n_folders,
                        if n_folders == 1 { "" } else { "s" }
                    ))
                    .size(11.5)
                    .color(TEXT_MUTED),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let scrape_resp =
                    button(ui, "Scrape…", Some(Icon::Sparkle), BtnKind::Secondary, true);
                if scrape_resp.clicked() {
                    self.scrape_open = true;
                    self.scrape_missing_cache = None;
                }
                scrape_resp.on_hover_text("Fetch metadata/posters from TMDB (opt-in)");

                let folders_resp = button(
                    ui,
                    "Folders",
                    Some(Icon::Folder),
                    BtnKind::Toggle(self.show_folders),
                    true,
                );
                if folders_resp.clicked() {
                    self.show_folders = !self.show_folders;
                }
                folders_resp.on_hover_text("Registered scan folders (remove, rescan…)");

                ui.scope(|ui| {
                    ui.spacing_mut().interact_size.y = 34.0;
                    let r = egui::ComboBox::from_id_salt("sort_picker")
                        .selected_text(RichText::new(self.sort_by.label()).size(12.5))
                        .width(126.0)
                        .show_ui(ui, |ui| {
                            for opt in [
                                SortBy::Title,
                                SortBy::Year,
                                SortBy::Rating,
                                SortBy::Runtime,
                                SortBy::DateAdded,
                            ] {
                                ui.selectable_value(&mut self.sort_by, opt, opt.label());
                            }
                        });
                    r.response.on_hover_text("Sort library");
                });

                let input = text_input(
                    ui,
                    "library-search",
                    &mut self.search,
                    "Search library… ( / )",
                    search_w,
                    Some(Icon::Search),
                    false,
                    true,
                    self.search_focus_pending,
                );
                if input.clear_clicked {
                    self.search.clear();
                }
                if input.changed || input.clear_clicked {
                    // The heading count pill was laid out before this field;
                    // repaint immediately so it reflects the new query.
                    ui.ctx().request_repaint();
                }
                self.search_focus_pending = false;
            });
        });
        ui.add_space(10.0);

        // Row 2: kind filter chips on the left, live job / filter state right.
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.spacing_mut().item_spacing.y = 6.0;
            for (label, filter) in [
                ("All", None),
                ("Movies", Some(MediaKind::Movie)),
                ("Episodes", Some(MediaKind::Episode)),
                ("Audio", Some(MediaKind::Audio)),
            ] {
                let selected = self.kind_filter == filter && !self.continue_only;
                if chip(ui, label, selected, true).clicked() {
                    self.kind_filter = filter;
                    self.continue_only = false;
                }
            }
            if chip(ui, "Continue", self.continue_only, true)
                .on_hover_text("Only films/tracks you started but haven't finished")
                .clicked()
            {
                self.continue_only = !self.continue_only;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if let Some(job) = &self.scrape_job {
                    // Short on purpose: the full "index/total — title" readout
                    // lives in the Scraper window.
                    ui.add(egui::Spinner::new().size(13.0).color(ACCENT_LIGHT));
                    ui.label(
                        RichText::new(format!("Scraping {}/{}", job.finished, job.total))
                            .size(11.5)
                            .color(ACCENT_LIGHT),
                    );
                }
                if let Some(job) = &self.scan_job {
                    ui.add(egui::Spinner::new().size(13.0).color(ACCENT_LIGHT));
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "Scanning… {}{}",
                                job.found,
                                if job.current.is_empty() {
                                    String::new()
                                } else {
                                    format!(" · {}", job.current)
                                }
                            ))
                            .size(11.5)
                            .color(ACCENT_LIGHT),
                        )
                        .truncate(),
                    );
                }
            });
        });
        ui.add_space(10.0);

        if self.show_folders {
            let mut remove: Option<PathBuf> = None;
            egui::Frame::none()
                .fill(SURFACE)
                .stroke(Stroke::new(1.0_f32, BORDER))
                .rounding(Rounding::same(12.0))
                .inner_margin(Margin::same(14.0))
                .show(ui, |ui| {
                    let w = ui.available_width();
                    ui.set_width(w);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("LIBRARY FOLDERS")
                                .size(10.0)
                                .strong()
                                .color(TEXT_MUTED),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new("Rescans refresh every folder")
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );
                        });
                    });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Add as many locations or drives as needed with “Scan folder…” in the top bar.",
                        )
                        .size(11.5)
                        .color(TEXT_DIM),
                    );
                    ui.add_space(6.0);
                    if self.folders.is_empty() {
                        ui.label(
                            RichText::new("No folders registered yet.")
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                    }
                    for folder in &self.folders {
                        ui.horizontal(|ui| {
                            let (ir, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                            paint_icon(ui.painter(), Icon::Folder, ir, ACCENT_LIGHT);
                            let path_text = folder.display().to_string();
                            let avail = (ui.available_width() - 120.0).max(80.0);
                            ui.allocate_ui_with_layout(
                                vec2(avail, 22.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&path_text).size(12.0).color(TEXT_DIM),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&path_text);
                                },
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if button(
                                    ui,
                                    "Remove",
                                    Some(Icon::Close),
                                    BtnKind::DangerGhost,
                                    true,
                                )
                                .clicked()
                                {
                                    remove = Some(folder.clone());
                                }
                            });
                        });
                    }
                });
            ui.add_space(12.0);
            if let Some(folder) = remove {
                // Confirm first: removing a folder drops all its entries.
                self.confirm_remove = Some(ConfirmRemove::Folder(folder));
            }
        }

        // Recompute after the header widgets so search/kind edits apply to
        // the grid on the very same frame.
        let needle = self.search.trim().to_lowercase();

        // Continue Watching shelf: in-progress items, most recently played
        // first. Only in the unfiltered browse view (the Continue chip and
        // search already narrow the grid below to the same set).
        let mut strip_poster_wanted: Vec<PathBuf> = Vec::new();
        let mut strip_poster_new: Vec<PathBuf> = Vec::new();
        let mut strip_clicked: Option<PathBuf> = None;
        if self.kind_filter.is_none() && !self.continue_only && needle.is_empty() {
            let continue_indices = continue_entry_indices(&self.entries);
            if !continue_indices.is_empty() {
                let frame = self.poster_frame;
                ui.label(
                    RichText::new("CONTINUE WATCHING")
                        .size(10.5)
                        .strong()
                        .color(TEXT_MUTED),
                );
                ui.add_space(4.0);
                egui::ScrollArea::horizontal()
                    .id_salt("continue-watching")
                    .max_height(112.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 12.0;
                            for &idx in &continue_indices {
                                let entry = &self.entries[idx];
                                if self.poster_textures.contains_key(&entry.path) {
                                    self.poster_last_used.insert(entry.path.clone(), frame);
                                } else if self.poster_paths.get(&entry.path) != Some(&None) {
                                    strip_poster_wanted.push(entry.path.clone());
                                    if !self.poster_pending.contains(&entry.path) {
                                        self.poster_pending.insert(entry.path.clone());
                                        strip_poster_new.push(entry.path.clone());
                                    }
                                }
                                let tex = self.poster_textures.get(&entry.path);
                                let (rect, resp) =
                                    ui.allocate_exact_size(vec2(150.0, 106.0), Sense::click());
                                let mini_poster = Rect::from_min_size(rect.min, vec2(150.0, 72.0));
                                paint_cover(
                                    ui.painter(),
                                    mini_poster,
                                    tex,
                                    Rounding::same(8.0),
                                    poster_color(entry),
                                );
                                if let Some(frac) = progress_fraction(entry) {
                                    let track = Rect::from_min_size(
                                        pos2(mini_poster.left(), mini_poster.bottom() - 4.0),
                                        vec2(mini_poster.width(), 4.0),
                                    );
                                    ui.painter().rect_filled(
                                        track,
                                        Rounding::ZERO,
                                        Color32::from_black_alpha(140),
                                    );
                                    ui.painter().rect_filled(
                                        Rect::from_min_size(
                                            track.min,
                                            vec2(track.width() * frac, 4.0),
                                        ),
                                        Rounding::ZERO,
                                        ACCENT,
                                    );
                                }
                                let title_galley = fit_line(
                                    ui.painter(),
                                    &entry.title,
                                    FontId::proportional(12.0),
                                    146.0,
                                );
                                ui.painter().galley(
                                    rect.min + vec2(0.0, 76.0),
                                    title_galley,
                                    TEXT,
                                );
                                let total = entry.effective_duration_secs().unwrap_or(0.0);
                                let left = (total - entry.progress_secs.unwrap_or(0.0)).max(0.0);
                                ui.painter().text(
                                    rect.min + vec2(0.0, 94.0),
                                    Align2::LEFT_TOP,
                                    format!("{} left", fmt_secs(left)),
                                    FontId::proportional(10.5),
                                    TEXT_MUTED,
                                );
                                if resp.clicked() {
                                    strip_clicked = Some(entry.path.clone());
                                }
                                resp.on_hover_text(card_tooltip(entry));
                            }
                        });
                    });
                ui.add_space(12.0);
            }
        }

        let visible_count = (0..self.entries.len())
            .filter(|&i| self.entry_visible(i, &needle, self.kind_filter, self.continue_only))
            .count();
        if visible_count == 0 {
            if let Some(worker) = &self.poster_worker {
                worker.clear_wanted();
            }
            let avail_h = ui.available_height();
            ui.vertical_centered(|ui| {
                ui.add_space((avail_h / 2.0 - 130.0).max(20.0));
                let (rect, _) = ui.allocate_exact_size(vec2(60.0, 60.0), Sense::hover());
                let c = rect.center();
                ui.painter().circle_filled(c, 30.0, SURFACE);
                ui.painter()
                    .circle_stroke(c, 30.0, Stroke::new(1.0_f32, BORDER));
                paint_icon(
                    ui.painter(),
                    Icon::Search,
                    Rect::from_center_size(c, vec2(26.0, 26.0)),
                    TEXT_MUTED,
                );
                ui.add_space(14.0);
                let msg = if needle.is_empty() {
                    "Nothing matches this filter.".to_string()
                } else {
                    format!("No matches for “{needle}”.")
                };
                ui.label(RichText::new(msg).size(16.0).strong().color(TEXT));
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Try a different search or reset the filters below.")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                ui.add_space(14.0);
                ui.allocate_ui_with_layout(
                    vec2(210.0, 34.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if button(
                            ui,
                            "Clear search",
                            Some(Icon::Close),
                            BtnKind::Secondary,
                            !self.search.is_empty(),
                        )
                        .clicked()
                        {
                            self.search.clear();
                        }
                        if button(
                            ui,
                            "All kinds",
                            None,
                            BtnKind::Secondary,
                            self.kind_filter.is_some(),
                        )
                        .clicked()
                        {
                            self.kind_filter = None;
                            self.continue_only = false;
                        }
                    },
                );
            });
        } else {
            let mut clicked: Option<PathBuf> = None;
            // Right-click menu actions (applied after the scroll area, once the
            // immutable borrow of `self.entries` is over).
            let mut menu_action: Option<CardAction> = None;
            self.poster_frame += 1;
            let frame = self.poster_frame;
            // Visible cards whose poster still needs resolving/decoding. These
            // are handed to the background worker after the scroll area; the
            // UI thread never touches poster image files itself, so scrolling
            // stays smooth even on a slow HDD.
            // Seeded with any Continue-shelf poster requests from above so
            // the worker's wanted-set includes shelf art this frame.
            let mut wanted_now: Vec<PathBuf> = std::mem::take(&mut strip_poster_wanted);
            let mut new_requests: Vec<PathBuf> = std::mem::take(&mut strip_poster_new);

            let order = self.display_order().to_vec();
            let kind_filter = self.kind_filter;
            let continue_only = self.continue_only;
            // Filter once, then virtualize the grid: only cards in the visible
            // rows (plus one row of overscan) allocate widgets, run context
            // menus, or request artwork. A 5,000-film library therefore costs
            // the same per frame as a 50-film one.
            let visible_indices: Vec<usize> = order
                .into_iter()
                .filter(|&idx| self.entry_visible(idx, &needle, kind_filter, continue_only))
                .collect();
            egui::ScrollArea::vertical()
                .auto_shrink([false; 2])
                .show_viewport(ui, |ui, viewport| {
                    let card_size = egui::vec2(CARD_W, CARD_POSTER_H + CARD_TEXT_H);
                    let row_h = card_size.y + CARD_GAP;
                    let avail_w = ui.available_width();
                    let cols = (((avail_w + CARD_GAP) / (CARD_W + CARD_GAP)).floor() as usize)
                        .max(1);
                    let rows = visible_indices.len().div_ceil(cols);
                    if rows == 0 {
                        return;
                    }
                    let total_h = (rows as f32 * row_h - CARD_GAP).max(0.0);
                    let (_, content_rect) = ui.allocate_space(vec2(avail_w, total_h));
                    let origin = content_rect.min;
                    let first_row = ((viewport.min.y.max(0.0) / row_h).floor() as usize)
                        .saturating_sub(1);
                    let last_row =
                        (((viewport.max.y.max(0.0) / row_h).ceil() as usize) + 1).min(rows);
                    for row in first_row..last_row {
                        for col in 0..cols {
                            let Some(&idx) = visible_indices.get(row * cols + col) else {
                                break;
                            };
                            let entry = &self.entries[idx];
                            let card_rect = Rect::from_min_size(
                                origin
                                    + vec2(
                                        col as f32 * (CARD_W + CARD_GAP),
                                        row as f32 * row_h,
                                    ),
                                card_size,
                            );
                            let on_screen = ui.is_rect_visible(card_rect);
                            // Cover art is resolved and decoded in the
                            // background; overscan rows are requested ahead
                            // so the next row appears with its posters ready.
                            if self.poster_textures.contains_key(&entry.path) {
                                if on_screen {
                                    self.poster_last_used.insert(entry.path.clone(), frame);
                                }
                            } else if self.poster_paths.get(&entry.path) != Some(&None) {
                                wanted_now.push(entry.path.clone());
                                if !self.poster_pending.contains(&entry.path) {
                                    self.poster_pending.insert(entry.path.clone());
                                    new_requests.push(entry.path.clone());
                                }
                            }
                            if !on_screen {
                                continue;
                            }
                            let resp = ui.interact(
                                card_rect,
                                ui.make_persistent_id(("library-card", idx)),
                                Sense::click(),
                            );
                            if resp.clicked() {
                                clicked = Some(entry.path.clone());
                            }
                            // Right-click menu: play, scrape, reveal, copy path,
                            // remove. (A bare right-click used to launch a TMDB
                            // scrape immediately — one stray click away from a
                            // network run the user may not have wanted.)
                            resp.clone().context_menu(|ui| {
                                let e = &self.entries[idx];
                                ui.set_min_width(228.0);
                                ui.label(
                                    RichText::new(ellipsize(&e.title, 34))
                                        .size(13.0)
                                        .strong()
                                        .color(TEXT),
                                );
                                let mut sub = e.kind.label().to_string();
                                let facts = card_facts(e);
                                if !facts.is_empty() {
                                    sub.push_str(" · ");
                                    sub.push_str(&facts);
                                }
                                ui.label(RichText::new(sub).size(10.5).color(TEXT_MUTED));
                                ui.add_space(4.0);
                                ui.separator();
                                let mw = 224.0;
                                if button_full(
                                    ui,
                                    "Play",
                                    Some(Icon::Play),
                                    BtnKind::Ghost,
                                    true,
                                    mw,
                                )
                                .clicked()
                                {
                                    menu_action = Some(CardAction::Play(e.path.clone()));
                                    ui.close_menu();
                                }
                                let watched_label = if e.watched {
                                    "Mark as not watched"
                                } else {
                                    "Mark as watched"
                                };
                                if button_full(
                                    ui,
                                    watched_label,
                                    Some(Icon::Check),
                                    BtnKind::Ghost,
                                    true,
                                    mw,
                                )
                                .clicked()
                                {
                                    menu_action =
                                        Some(CardAction::SetWatched(e.path.clone(), !e.watched));
                                    ui.close_menu();
                                }
                                let scrape_btn = button_full(
                                    ui,
                                    "Scrape from TMDB…",
                                    Some(Icon::Sparkle),
                                    BtnKind::Ghost,
                                    e.kind == MediaKind::Movie,
                                    mw,
                                );
                                if scrape_btn.clicked() {
                                    menu_action = Some(CardAction::Scrape(e.clone()));
                                    ui.close_menu();
                                }
                                if e.kind != MediaKind::Movie {
                                    scrape_btn.on_hover_text("Only movies can be scraped");
                                }
                                // Queue management: play next or add to end.
                                let queue_next = button_full(
                                    ui,
                                    "Play Next",
                                    Some(Icon::Next),
                                    BtnKind::Ghost,
                                    true,
                                    mw,
                                );
                                if queue_next.clicked() {
                                    menu_action = Some(CardAction::QueueNext(e.path.clone()));
                                    ui.close_menu();
                                }
                                let queue_last = button_full(
                                    ui,
                                    "Add to Queue",
                                    Some(Icon::Plus),
                                    BtnKind::Ghost,
                                    true,
                                    mw,
                                );
                                if queue_last.clicked() {
                                    menu_action = Some(CardAction::QueueLast(e.path.clone()));
                                    ui.close_menu();
                                }
                                #[cfg(windows)]
                                if button_full(
                                    ui,
                                    "Show in Explorer",
                                    Some(Icon::Folder),
                                    BtnKind::Ghost,
                                    true,
                                    mw,
                                )
                                .clicked()
                                {
                                    menu_action = Some(CardAction::Reveal(e.path.clone()));
                                    ui.close_menu();
                                }
                                if button_full(ui, "Copy path", None, BtnKind::Ghost, true, mw)
                                    .clicked()
                                {
                                    menu_action = Some(CardAction::CopyPath(e.path.clone()));
                                    ui.close_menu();
                                }
                                ui.separator();
                                if button_full(
                                    ui,
                                    "Remove from library…",
                                    Some(Icon::Close),
                                    BtnKind::DangerGhost,
                                    true,
                                    mw,
                                )
                                .clicked()
                                {
                                    menu_action = Some(CardAction::Remove(e.path.clone()));
                                    ui.close_menu();
                                }
                            });
                            // Hover: full title facts + plot (cards only show
                            // title/year/duration, which is pretty bare bones).
                            resp.clone().on_hover_text(card_tooltip(entry));
                            let tex = self.poster_textures.get(&entry.path);
                            paint_card(ui, card_rect, entry, tex, resp.hovered());
                        }
                    }
                });

            if self.poster_worker.is_some() || !new_requests.is_empty() {
                let ctx_handle = ui.ctx().clone();
                let generation = self.poster_generation;
                let cache_dir = self.poster_cache_dir.clone();
                let worker = self
                    .poster_worker
                    .get_or_insert_with(|| PosterWorker::spawn(ctx_handle, cache_dir));
                let requests = new_requests
                    .into_iter()
                    .map(|media_path| PosterRequest {
                        media_path,
                        generation,
                    })
                    .collect();
                worker.update(wanted_now, requests);
            }

            if let Some(path) = clicked {
                self.play_from_library(ui.ctx(), &path);
            }
            match menu_action {
                Some(CardAction::Play(path)) => self.play_from_library(ui.ctx(), &path),
                Some(CardAction::QueueNext(path)) => {
                    self.queue_insert_after_current(&path);
                    self.status = "Queued next.".into();
                }
                Some(CardAction::QueueLast(path)) => {
                    self.queue_push(&path);
                    self.status = "Added to queue.".into();
                }
                Some(CardAction::Scrape(entry)) => {
                    let ctx = ui.ctx().clone();
                    self.start_scrape(vec![entry], &ctx);
                }
                Some(CardAction::Remove(path)) => {
                    self.confirm_remove = Some(ConfirmRemove::Entry(path));
                }
                Some(CardAction::Reveal(path)) => reveal_in_explorer(&path),
                Some(CardAction::CopyPath(path)) => {
                    ui.ctx().copy_text(path.display().to_string());
                    self.status = "Path copied.".into();
                }
                Some(CardAction::SetWatched(path, watched)) => {
                    let name = self
                        .entries
                        .iter()
                        .find(|e| e.path == path)
                        .map(|e| e.title.clone())
                        .unwrap_or_default();
                    let result = self.library.as_mut().map(|lib| {
                        lib.set_watched(&path, watched)?;
                        if watched {
                            // A watched film has no resume point: it leaves
                            // the Continue shelf immediately.
                            lib.set_progress(&path, 0.0)?;
                        }
                        Ok::<(), oxide_core::LibError>(())
                    });
                    match result {
                        Some(Ok(())) => {
                            if let Some(e) = self.entries.iter_mut().find(|e| e.path == path) {
                                e.watched = watched;
                                if watched {
                                    e.progress_secs = None;
                                }
                            }
                            self.status = format!(
                                "{name}: {}",
                                if watched {
                                    "marked as watched"
                                } else {
                                    "marked as not watched"
                                }
                            );
                        }
                        Some(Err(e)) => {
                            self.status = format!("Could not update watched state: {e}");
                        }
                        None => {}
                    }
                }
                None => {}
            }
            if let Some(path) = strip_clicked.take() {
                self.play_from_library(ui.ctx(), &path);
            }
        }
    }

    /// While playback owns the screen the library grid is not visible: stop
    /// spending disk time on library posters. For audio playback the Now
    /// Playing cover is fetched through the same background worker (and disk
    /// thumbnail cache), so no image is decoded on the UI thread.
    fn drive_playback_posters(&mut self) {
        let audio_path = match self.surface {
            Surface::Video => {
                if let Some(worker) = &self.poster_worker {
                    worker.clear_wanted();
                }
                return;
            }
            Surface::Audio => self.info.as_ref().map(|i| i.path.clone()),
            Surface::Idle => return,
        };
        let Some(path) = audio_path else {
            if let Some(worker) = &self.poster_worker {
                worker.clear_wanted();
            }
            return;
        };
        if self.poster_textures.contains_key(&path) {
            // Keep the Now Playing cover fresh in the LRU while on screen.
            self.poster_last_used
                .insert(path.clone(), self.poster_frame);
            if let Some(worker) = &self.poster_worker {
                worker.clear_wanted();
            }
            return;
        }
        if self.poster_paths.get(&path) == Some(&None) {
            if let Some(worker) = &self.poster_worker {
                worker.clear_wanted();
            }
            return;
        }
        let request = if self.poster_pending.contains(&path) {
            None
        } else {
            self.poster_pending.insert(path.clone());
            Some(PosterRequest {
                media_path: path.clone(),
                generation: self.poster_generation,
            })
        };
        let ctx_handle = self.last_ctx.clone();
        let cache_dir = self.poster_cache_dir.clone();
        let worker = self
            .poster_worker
            .get_or_insert_with(|| PosterWorker::spawn(ctx_handle, cache_dir));
        worker.update(vec![path], request.into_iter().collect());
    }

    /// Take in finished poster thumbnails from the background worker, upload
    /// them as GPU textures, and evict least-recently-used textures beyond the
    /// cache cap. Results from an older library generation are dropped, as are
    /// requests the worker skipped because they scrolled out of view.
    fn step_posters(&mut self, ctx: &egui::Context) {
        self.poster_frame = self.poster_frame.wrapping_add(1);
        let mut incoming: Vec<PosterResult> = Vec::new();
        if let Some(worker) = self.poster_worker.as_ref() {
            while let Ok(result) = worker.results.try_recv() {
                incoming.push(result);
            }
        }
        for result in incoming {
            if result.generation != self.poster_generation {
                continue;
            }
            self.poster_pending.remove(&result.media_path);
            match result.outcome {
                PosterOutcome::Ready {
                    poster_path,
                    width,
                    height,
                    rgb,
                } => {
                    if width == 0 || height == 0 || rgb.len() < width as usize * height as usize * 3 {
                        self.poster_paths.insert(result.media_path, None);
                        continue;
                    }
                    self.poster_paths
                        .insert(result.media_path.clone(), Some(poster_path));
                    let image =
                        egui::ColorImage::from_rgb([width as usize, height as usize], &rgb);
                    let tex = ctx.load_texture(
                        format!("poster:{}", result.media_path.display()),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.poster_textures.insert(result.media_path.clone(), tex);
                    self.poster_last_used
                        .insert(result.media_path, self.poster_frame);
                }
                // Missing, undecodable or too-large artwork: remember it so
                // the card keeps its placeholder and we never retry it.
                PosterOutcome::Unavailable => {
                    self.poster_paths.insert(result.media_path, None);
                }
                PosterOutcome::Skipped => {}
            }
        }
        while self.poster_textures.len() > POSTER_CACHE_MAX {
            // Textures without a last-used stamp (defensive: every insert
            // path sets one today) count as oldest instead of making the
            // loop give up with the cache still over capacity.
            let oldest = self
                .poster_textures
                .keys()
                .min_by_key(|k| self.poster_last_used.get(*k).copied().unwrap_or(0))
                .cloned();
            match oldest {
                Some(path) => {
                    self.poster_textures.remove(&path);
                    self.poster_last_used.remove(&path);
                }
                None => break,
            }
        }
    }
}

/// Width of one library card (the poster area).
const CARD_W: f32 = 160.0;
/// Height of the poster area of a card.
const CARD_POSTER_H: f32 = 232.0;
/// Height reserved under the poster for the wrapped title and meta line.
const CARD_TEXT_H: f32 = 58.0;
/// Gap between library cards.
const CARD_GAP: f32 = 14.0;
/// Max decoded poster textures kept in memory (LRU-evicted beyond this).
/// Visible cards on a large window are ~30–45, so this covers several screens
/// of scroll-back without unbounded GPU memory use.
const POSTER_CACHE_MAX: usize = 192;
/// Thumbnail bounds for decoded posters (≈2× the card size, aspect preserved).
const POSTER_THUMB_W: u32 = 288;
const POSTER_THUMB_H: u32 = 432;
/// JPEG quality for the on-disk thumbnail cache (small files, good enough for
/// a 288×432 card poster).
const POSTER_JPEG_QUALITY: u8 = 88;
/// Bump when thumbnail size/encoding changes to invalidate disk cache entries.
const POSTER_CACHE_VERSION: &str = "oxide-poster-v1";

/// Draw one library card inside `rect`: rounded cover art (or a designed
/// placeholder), kind + rating badges, a hover play disc, title and meta.
fn paint_card(
    ui: &egui::Ui,
    rect: egui::Rect,
    entry: &MediaEntry,
    texture: Option<&egui::TextureHandle>,
    hovered: bool,
) {
    let painter = ui.painter();
    let rounding = Rounding::same(11.0);
    let poster = Rect::from_min_size(rect.min, vec2(rect.width(), CARD_POSTER_H));
    let fallback = poster_color(entry);
    paint_cover(painter, poster, texture, rounding, fallback);
    if texture.is_none() {
        // Placeholder art: large monogram (or a music note for audio) on
        // the title-derived colour, with a soft dark disc behind it.
        painter.circle_filled(poster.center(), 38.0, Color32::from_black_alpha(30));
        match entry.kind {
            MediaKind::Audio => {
                let disc = Rect::from_center_size(poster.center(), vec2(46.0, 46.0));
                paint_icon(painter, Icon::Music, disc, Color32::from_white_alpha(232));
            }
            _ => {
                let text = initials_of(&entry.title);
                let font = FontId::proportional(40.0);
                painter.text(
                    poster.center() + vec2(0.0, 2.0),
                    Align2::CENTER_CENTER,
                    &text,
                    font.clone(),
                    Color32::from_black_alpha(70),
                );
                painter.text(
                    poster.center(),
                    Align2::CENTER_CENTER,
                    &text,
                    font,
                    Color32::from_white_alpha(235),
                );
            }
        }
    }

    // Slight darkening + centred play disc on hover.
    if hovered {
        painter.rect_filled(poster, rounding, Color32::from_black_alpha(72));
        let c = poster.center();
        painter.circle_filled(c + vec2(0.0, 2.0), 24.0, Color32::from_black_alpha(90));
        painter.circle_filled(c, 23.0, ACCENT);
        paint_icon(
            painter,
            Icon::Play,
            Rect::from_center_size(c + vec2(1.5, 0.0), vec2(22.0, 22.0)),
            Color32::WHITE,
        );
    }

    // In-progress bar along the poster's bottom edge (Kodi-style).
    if let Some(frac) = progress_fraction(entry) {
        let track = Rect::from_min_size(
            pos2(poster.left(), poster.bottom() - 4.0),
            vec2(poster.width(), 4.0),
        );
        painter.rect_filled(track, Rounding::ZERO, Color32::from_black_alpha(140));
        let fill = Rect::from_min_size(track.min, vec2(track.width() * frac, 4.0));
        painter.rect_filled(fill, Rounding::ZERO, ACCENT);
    }

    // Watched badge, bottom-right: green disc with a dark check.
    if entry.watched {
        let c = pos2(poster.right() - 17.0, poster.bottom() - 18.0);
        painter.circle_filled(c, 11.0, SUCCESS);
        let check_stroke = Stroke::new(2.2_f32, Color32::from_rgb(10, 26, 18));
        painter.line_segment(
            [pos2(c.x - 5.0, c.y), pos2(c.x - 1.0, c.y + 4.0)],
            check_stroke,
        );
        painter.line_segment(
            [pos2(c.x - 1.0, c.y + 4.0), pos2(c.x + 5.0, c.y - 4.0)],
            check_stroke,
        );
    }

    // Kind badge, top-left: dark translucent pill with a colour-coded dot.
    let kind_color = match entry.kind {
        MediaKind::Movie => ACCENT_LIGHT,
        MediaKind::Episode => SUCCESS,
        MediaKind::Audio => GOLD,
    };
    let kind_text = entry.kind.label().to_uppercase();
    let kind_galley = painter.layout_no_wrap(kind_text, FontId::proportional(9.5), Color32::WHITE);
    let badge_h = 20.0;
    let badge_w = 23.0 + kind_galley.size().x;
    let badge = Rect::from_min_size(poster.left_top() + vec2(7.0, 7.0), vec2(badge_w, badge_h));
    let badge_r = Rounding::same(6.0);
    painter.rect_filled(badge, badge_r, Color32::from_rgba_unmultiplied(9, 11, 17, 205));
    painter.rect_stroke(
        badge,
        badge_r,
        Stroke::new(1.0_f32, Color32::from_white_alpha(26)),
    );
    painter.circle_filled(pos2(badge.left() + 9.0, badge.center().y), 2.5, kind_color);
    painter.galley(
        pos2(
            badge.left() + 15.0,
            badge.center().y - kind_galley.size().y / 2.0,
        ),
        kind_galley,
        Color32::WHITE,
    );

    // Rating badge, top-right: gold star on a warm dark pill.
    if let Some(rating) = entry.rating {
        let rating_text = format!("★ {rating:.1}");
        let rating_galley = painter.layout_no_wrap(rating_text, FontId::proportional(11.0), GOLD);
        let size = rating_galley.size() + vec2(14.0, 5.0);
        let r = Rect::from_min_size(
            pos2(poster.right() - 7.0 - size.x, poster.top() + 7.0),
            size,
        );
        let rr = Rounding::same(7.0);
        painter.rect_filled(r, rr, Color32::from_rgba_unmultiplied(24, 19, 7, 215));
        painter.rect_stroke(
            r,
            rr,
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(247, 197, 86, 95)),
        );
        painter.galley(
            pos2(r.left() + 7.0, r.center().y - rating_galley.size().y / 2.0),
            rating_galley,
            GOLD,
        );
    }

    // Edge: always-on subtle separation; accent ring on hover.
    painter.rect_stroke(
        poster,
        rounding,
        Stroke::new(1.0_f32, Color32::from_black_alpha(85)),
    );
    if hovered {
        painter.rect_stroke(poster, rounding, Stroke::new(2.0_f32, ACCENT));
    }

    // Title under the poster (max two lines), then a muted meta line
    // pinned to the bottom of the card.
    let title_color = if hovered { Color32::WHITE } else { TEXT };
    let galley = title_galley(painter, &entry.title, rect.width() - 4.0);
    painter.galley(poster.left_bottom() + vec2(2.0, 7.0), galley, title_color);
    let meta = card_meta(entry);
    if !meta.is_empty() {
        let font = FontId::proportional(11.0);
        let g = fit_line(painter, &meta, font, rect.width() - 4.0);
        let meta_color = if hovered { TEXT_DIM } else { TEXT_MUTED };
        painter.galley(pos2(rect.left() + 2.0, rect.bottom() - 15.0), g, meta_color);
    }
}

/// Card meta line without the rating (the rating has its own badge on the
/// poster): `"2024 · 0:05 · 360p"`.
fn card_meta(entry: &MediaEntry) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(year) = entry.year {
        parts.push(year.to_string());
    }
    if let Some(secs) = entry.effective_duration_secs() {
        parts.push(fmt_secs(secs));
    }
    if entry.has_video && entry.height > 0 {
        parts.push(resolution_class(entry.width, entry.height));
    }
    parts.join(" · ")
}

/// Lay out `text` wrapped to `width`, ellipsised until it fits `max_rows`.
fn layout_clamped(
    painter: &egui::Painter,
    text: &str,
    font: FontId,
    color: Color32,
    width: f32,
    max_rows: usize,
) -> std::sync::Arc<egui::Galley> {
    let mut text = ellipsize(text, 80);
    loop {
        let galley = painter.layout(text.clone(), font.clone(), color, width);
        if galley.rows.len() <= max_rows {
            return galley;
        }
        let chars = text.chars().count();
        if chars <= 9 {
            return galley;
        }
        let keep = chars - 6;
        text = format!("{}…", text.chars().take(keep - 1).collect::<String>());
    }
}

/// Lay out a single line in `font`, ellipsised to fit `max_w`.
fn fit_line(
    painter: &egui::Painter,
    text: &str,
    font: FontId,
    max_w: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut text = ellipsize(text, 46);
    loop {
        let galley = painter.layout_no_wrap(text.clone(), font.clone(), Color32::PLACEHOLDER);
        if galley.size().x <= max_w || text.chars().count() <= 3 {
            return galley;
        }
        let chars = text.chars().count();
        let keep = chars - 3;
        text = format!("{}…", text.chars().take(keep - 1).collect::<String>());
    }
}

/// Lay out a card title at 13.5 pt wrapped to `width`, ellipsised so it fits
/// two lines (`CARD_TEXT_H` holds two lines plus the meta line; a third
/// would overpaint the row below). Laid out with a placeholder colour so
/// the caller's `painter.galley` fallback colour applies.
fn title_galley(painter: &egui::Painter, title: &str, width: f32) -> std::sync::Arc<egui::Galley> {
    layout_clamped(
        painter,
        title,
        FontId::proportional(13.5),
        Color32::PLACEHOLDER,
        width,
        2,
    )
}

/// A decoded card-sized poster thumbnail in interleaved RGB24.
struct PosterThumb {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

/// One poster request for the background worker.
struct PosterRequest {
    media_path: PathBuf,
    generation: u64,
}

/// Result of resolving/decoding one poster request.
enum PosterOutcome {
    /// Thumbnail ready; `poster_path` is the source artwork file.
    Ready {
        poster_path: PathBuf,
        width: u32,
        height: u32,
        rgb: Vec<u8>,
    },
    /// No artwork next to the media, or the artwork could not be decoded.
    Unavailable,
    /// The card scrolled away before the worker started on it.
    Skipped,
}

/// One message from the background poster worker back to the UI.
struct PosterResult {
    media_path: PathBuf,
    generation: u64,
    outcome: PosterOutcome,
}

/// Shared queue between the UI thread and the single poster worker.
struct PosterQueue {
    pending: VecDeque<PosterRequest>,
    /// Media paths whose cards are currently visible and still need a poster.
    wanted: HashSet<PathBuf>,
    stop: bool,
}

/// Background cover-art worker: resolves poster paths, decodes thumbnails and
/// fills the on-disk thumbnail cache off the UI thread. A single thread keeps
/// disk access sequential — much friendlier to a mechanical HDD than decoding
/// several full-size posters on the render thread — and stale requests for
/// cards that scrolled out of view are skipped.
struct PosterWorker {
    shared: Arc<(Mutex<PosterQueue>, Condvar)>,
    results: Receiver<PosterResult>,
    handle: Option<JoinHandle<()>>,
}

impl PosterWorker {
    fn spawn(ctx: egui::Context, cache_dir: PathBuf) -> Self {
        let shared = Arc::new((
            Mutex::new(PosterQueue {
                pending: VecDeque::new(),
                wanted: HashSet::new(),
                stop: false,
            }),
            Condvar::new(),
        ));
        let (tx, rx) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("oxide-posters".into())
            .spawn(move || poster_worker_loop(thread_shared, tx, ctx, cache_dir))
            .ok();
        Self {
            shared,
            results: rx,
            handle,
        }
    }

    /// Replace the set of visible wanted cards and enqueue newly visible
    /// requests. New requests go to the front (in display order) so the cards
    /// currently on screen are serviced before older queued work.
    fn update(&self, wanted: Vec<PathBuf>, requests: Vec<PosterRequest>) {
        let (lock, cv) = &*self.shared;
        let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
        queue.wanted.clear();
        queue.wanted.extend(wanted);
        for request in requests.into_iter().rev() {
            queue.pending.push_front(request);
        }
        if !queue.pending.is_empty() {
            cv.notify_one();
        }
    }

    /// Mark every queued request stale (used while playback owns the screen
    /// and when a search/filter hides the grid).
    fn clear_wanted(&self) {
        let (lock, _) = &*self.shared;
        let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
        queue.wanted.clear();
    }

    /// Drop queued work after a library reload (in-flight results are ignored
    /// via their generation counter).
    fn reset(&self) {
        let (lock, _) = &*self.shared;
        let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
        queue.pending.clear();
        queue.wanted.clear();
    }
}

impl Drop for PosterWorker {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.shared;
            let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
            queue.stop = true;
            queue.pending.clear();
            cv.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn poster_worker_loop(
    shared: Arc<(Mutex<PosterQueue>, Condvar)>,
    results: mpsc::Sender<PosterResult>,
    ctx: egui::Context,
    cache_dir: PathBuf,
) {
    loop {
        let request = {
            let (lock, cv) = &*shared;
            let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if queue.stop {
                    return;
                }
                if let Some(request) = queue.pending.pop_front() {
                    if queue.wanted.contains(&request.media_path) {
                        break request;
                    }
                    // Scrolled out of view before we got to it: tell the UI
                    // so it can clear its in-flight marker and move on.
                    let _ = results.send(PosterResult {
                        media_path: request.media_path,
                        generation: request.generation,
                        outcome: PosterOutcome::Skipped,
                    });
                    ctx.request_repaint();
                    continue;
                }
                queue = cv.wait(queue).unwrap_or_else(|e| e.into_inner());
            }
        };

        let outcome = match library::find_poster(&request.media_path) {
            Some(poster_path) => match load_thumb_cached(&poster_path, &cache_dir) {
                Ok(thumb) => PosterOutcome::Ready {
                    poster_path,
                    width: thumb.width,
                    height: thumb.height,
                    rgb: thumb.rgb,
                },
                Err(_) => PosterOutcome::Unavailable,
            },
            None => PosterOutcome::Unavailable,
        };
        if results
            .send(PosterResult {
                media_path: request.media_path,
                generation: request.generation,
                outcome,
            })
            .is_err()
        {
            return; // UI dropped its receiver: shut down
        }
        ctx.request_repaint();
    }
}

/// Directory holding encoded poster thumbnails. Lives under the user's local
/// app data so it survives restarts (separate from the library database).
fn poster_cache_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("APPDATA"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Oxide")
        .join("poster-cache")
}

/// Stable cache filename for `poster`: path + size + mtime + cache version
/// hashed with FNV-1a, so replacing or touching the artwork invalidates it.
fn poster_cache_key(poster: &Path) -> Option<String> {
    let meta = std::fs::metadata(poster).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_hash(POSTER_CACHE_VERSION.as_bytes(), &mut hash);
    fnv1a_hash(poster.to_string_lossy().as_bytes(), &mut hash);
    fnv1a_hash(&meta.len().to_le_bytes(), &mut hash);
    fnv1a_hash(&modified.to_le_bytes(), &mut hash);
    Some(format!("{hash:016x}.jpg"))
}

fn fnv1a_hash(bytes: &[u8], hash: &mut u64) {
    for &byte in bytes {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

/// Read a cached JPEG thumbnail, rejecting corrupt or out-of-spec entries.
fn read_thumb_cache(path: &Path) -> Option<PosterThumb> {
    let bytes = std::fs::read(path).ok()?;
    let img = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).ok()?;
    let (width, height) = (img.width(), img.height());
    if width == 0 || height == 0 || width > POSTER_THUMB_W || height > POSTER_THUMB_H {
        return None;
    }
    Some(PosterThumb {
        width,
        height,
        rgb: img.to_rgb8().into_raw(),
    })
}

static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Write a JPEG thumbnail atomically (temp file + rename) so a crash can
/// never leave a half-written cache entry behind.
fn write_thumb_cache(path: &Path, thumb: &PosterThumb) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create cache dir: {e}"))?;
    }
    let mut encoded = Vec::new();
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, POSTER_JPEG_QUALITY);
    encoder
        .encode(
            &thumb.rgb,
            thumb.width,
            thumb.height,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("encode thumbnail: {e}"))?;
    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), seq));
    if let Err(e) = std::fs::write(&tmp, &encoded) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write thumbnail: {e}"));
    }
    if std::fs::rename(&tmp, path).is_err() {
        // Windows can refuse to replace an existing file that a reader has
        // open; remove the stale entry and retry once.
        let _ = std::fs::remove_file(path);
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("commit thumbnail: {e}"));
        }
    }
    Ok(())
}

/// Decode a full-size cover image and downscale it to a card thumbnail.
fn decode_poster_thumbnail(path: &Path) -> Result<PosterThumb, String> {
    // Reject absurd dimensions from the header alone: decoding a huge stray
    // image whole (then thumbnailing it) would waste memory and CPU.
    // (`into_dimensions` consumes its reader, hence the separate open.)
    let dims = image::ImageReader::open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?
        .with_guessed_format()
        .map_err(|e| format!("format {}: {e}", path.display()))?
        .into_dimensions()
        .map_err(|e| format!("dimensions {}: {e}", path.display()))?;
    if poster_too_large(dims.0, dims.1) {
        return Err(format!(
            "image too large ({}x{}): {}",
            dims.0,
            dims.1,
            path.display()
        ));
    }
    let img = image::ImageReader::open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?
        .with_guessed_format()
        .map_err(|e| format!("format {}: {e}", path.display()))?
        .decode()
        .map_err(|e| format!("decode {}: {e}", path.display()))?;
    // `thumbnail` scales to fit the bounds but also upscales small artwork;
    // keep small covers at their native size (sharper and smaller textures).
    let thumb = if img.width() <= POSTER_THUMB_W && img.height() <= POSTER_THUMB_H {
        img
    } else {
        img.thumbnail(POSTER_THUMB_W, POSTER_THUMB_H)
    };
    let (width, height) = (thumb.width(), thumb.height());
    if width == 0 || height == 0 || width > POSTER_THUMB_W || height > POSTER_THUMB_H {
        return Err(format!(
            "unexpected thumbnail size {width}x{height}: {}",
            path.display()
        ));
    }
    Ok(PosterThumb {
        width,
        height,
        rgb: thumb.to_rgb8().into_raw(),
    })
}

/// Load a thumbnail for `poster`, reusing the on-disk cache when valid and
/// otherwise decoding the original and writing the cache entry.
fn load_thumb_cached(poster: &Path, cache_dir: &Path) -> Result<PosterThumb, String> {
    let cache_path = poster_cache_key(poster).map(|name| cache_dir.join(name));
    if let Some(path) = &cache_path {
        if let Some(thumb) = read_thumb_cache(path) {
            return Ok(thumb);
        }
    }
    let thumb = decode_poster_thumbnail(poster)?;
    if let Some(path) = &cache_path {
        // Cache write failures must never stop the poster from displaying.
        let _ = write_thumb_cache(path, &thumb);
    }
    Ok(thumb)
}

/// Muted placeholder color derived from the title (stable per entry).
fn poster_color(entry: &MediaEntry) -> egui::Color32 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in entry.title.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    const PALETTE: [(u8, u8, u8); 8] = [
        (74, 92, 128),
        (98, 74, 128),
        (122, 74, 82),
        (128, 96, 62),
        (82, 116, 92),
        (62, 108, 118),
        (108, 106, 68),
        (92, 88, 122),
    ];
    let (r, g, b) = PALETTE[(h % PALETTE.len() as u64) as usize];
    egui::Color32::from_rgb(r, g, b)
}

/// Up to two initials from a title, for the poster placeholder.
fn initials_of(title: &str) -> String {
    let mut out = String::new();
    for word in title.split_whitespace() {
        if let Some(c) = word.chars().find(|c| c.is_alphanumeric()) {
            out.extend(c.to_uppercase());
            if out.chars().count() >= 2 {
                break;
            }
        }
    }
    if out.is_empty() {
        "?".to_string()
    } else {
        out
    }
}

/// Indices into `entries` in display order for `sort_by` (missing values
/// sort last; title breaks ties so ordering is stable and predictable).
fn sorted_order(entries: &[MediaEntry], sort_by: SortBy) -> Vec<usize> {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by(|&a, &b| {
        let (x, y) = (&entries[a], &entries[b]);
        let by_title = x.title.to_lowercase().cmp(&y.title.to_lowercase());
        let primary = match sort_by {
            SortBy::Title => by_title,
            SortBy::Year => y
                .year
                .unwrap_or(i32::MIN)
                .cmp(&x.year.unwrap_or(i32::MIN)),
            SortBy::Rating => y
                .rating
                .unwrap_or(f64::NEG_INFINITY)
                .partial_cmp(&x.rating.unwrap_or(f64::NEG_INFINITY))
                .unwrap_or(std::cmp::Ordering::Equal),
            SortBy::Runtime => y
                .effective_duration_secs()
                .unwrap_or(f64::NEG_INFINITY)
                .partial_cmp(&x.effective_duration_secs().unwrap_or(f64::NEG_INFINITY))
                .unwrap_or(std::cmp::Ordering::Equal),
            SortBy::DateAdded => y
                .added_at
                .cmp(&x.added_at)
                .then_with(|| by_title),
        };
        if primary == std::cmp::Ordering::Equal {
            by_title
        } else {
            primary
        }
    });
    order
}

/// Hover tooltip for a library card: heading facts plus the plot when the
/// entry has one (from NFO/scrape), truncated so the tooltip stays sane.
fn card_tooltip(entry: &MediaEntry) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut heading = entry.title.clone();
    if let Some(year) = entry.year {
        heading.push_str(&format!(" ({year})"));
    }
    if let Some(rating) = entry.rating {
        heading.push_str(&format!("  ★ {rating:.1}"));
    }
    if entry.has_video && entry.height > 0 {
        // Exact dimensions, not a bare "Np" from the height alone: a
        // 1920×800 scope encode is a 1080p-class picture, and calling it
        // "800p" (as this used to) reads as a wrong resolution.
        if entry.width > 0 {
            heading.push_str(&format!("  · {}×{}", entry.width, entry.height));
        } else {
            heading.push_str(&format!("  · {}p", entry.height));
        }
    }
    parts.push(heading);
    if !entry.genres.is_empty() {
        parts.push(entry.genres.join(" · "));
    }
    if let Some(plot) = entry.plot.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        let mut plot = plot.to_string();
        if plot.chars().count() > 280 {
            plot = format!("{}…", plot.chars().take(280).collect::<String>());
        }
        parts.push(plot);
    }
    parts.push("Click to play · right-click for options (scrape, reveal, remove)".to_string());
    parts.join("\n\n")
}

/// `"★ 8.1 · 2024 · 1:05:00 · 1080p"`-style facts line for a card
/// (rating/year/duration/resolution, each only when known).
/// Current Unix time in seconds (0 if the clock pre-dates the epoch).
fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Watched fraction (0–1) for the card progress bar, when a resume
/// position and a positive duration are both known.
fn progress_fraction(entry: &MediaEntry) -> Option<f32> {
    let progress = entry.progress_secs?;
    let total = entry.effective_duration_secs()?;
    if progress <= 0.0 || total <= 0.0 {
        None
    } else {
        Some(((progress / total) as f32).clamp(0.0, 1.0))
    }
}

/// Whether the entry is mid-watch: a saved position that resume would
/// actually offer (past the opening seconds, before the end margin).
fn in_progress(entry: &MediaEntry) -> bool {
    let total = entry.effective_duration_secs().unwrap_or(0.0);
    resume_position(entry.progress_secs, total).is_some()
}

/// Entry indices for the Continue Watching shelf: in-progress items,
/// most recently played first (title breaks ties / untimestamped rows).
fn continue_entry_indices(entries: &[MediaEntry]) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..entries.len())
        .filter(|&i| in_progress(&entries[i]))
        .collect();
    indices.sort_by(|&a, &b| {
        entries[b]
            .last_played_at
            .cmp(&entries[a].last_played_at)
            .then_with(|| entries[a].title.to_lowercase().cmp(&entries[b].title.to_lowercase()))
    });
    indices
}

fn card_facts(entry: &MediaEntry) -> String {
    let mut parts: Vec<String> = Vec::new();
    if entry.watched {
        parts.push("Watched".to_string());
    } else if let Some(frac) = progress_fraction(entry) {
        parts.push(format!("{}% watched", (frac * 100.0).round() as i64));
    }
    if let Some(rating) = entry.rating {
        parts.push(format!("★ {rating:.1}"));
    }
    let meta = card_meta(entry);
    if !meta.is_empty() {
        parts.push(meta);
    }
    parts.join(" · ")
}

/// Nominal resolution class (`"1080p"`, `"720p"`, …) for a `width×height`
/// picture.
///
/// Derived from the long edge (the width for landscape, the height for
/// portrait) mapped onto the standard width ladder — *not* from the height
/// alone. Height-only labelling called every scope/croppped encode wrong:
/// 1920×800 read "800p" and 1280×544 read "544p", although both are
/// 1080p/720p-class pictures by width. Sub-360p odd sizes fall back to
/// their short side (the vertical resolution for landscape).
fn resolution_class(width: u32, height: u32) -> String {
    let long = width.max(height);
    for (min_long, p) in [
        (7680, 4320),
        (3840, 2160),
        (2560, 1440),
        (1920, 1080),
        (1280, 720),
        (854, 480),
        (640, 360),
    ] {
        if long >= min_long {
            return format!("{p}p");
        }
    }
    let short = if width == 0 {
        height
    } else if height == 0 {
        width
    } else {
        width.min(height)
    };
    format!("{short}p")
}

/// Playback-speed presets cycled by the transport-bar speed button.
const SPEED_PRESETS: [f64; 6] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];

/// Normalise a UI playback speed (mirrors the core sanitiser): preset
/// values pass through, anything else finite is clamped to 0.25×–4× and
/// non-finite/non-positive becomes 1.0, so a corrupt persisted setting
/// can never wedge the sidecars.
fn sanitize_ui_speed(speed: f64) -> f64 {
    if speed.is_finite() && speed > 0.0 {
        speed.clamp(0.25, 4.0)
    } else {
        1.0
    }
}

/// The next preset above `current` (wrapping to the slowest), so the
/// speed button always lands on a preset even from a restored value.
fn next_speed(current: f64) -> f64 {
    let current = sanitize_ui_speed(current);
    for preset in SPEED_PRESETS {
        if preset > current + f64::EPSILON {
            return preset;
        }
    }
    SPEED_PRESETS[0]
}

/// Compact speed label for the transport bar (`1×`, `1.25×`, `0.5×`).
fn speed_label(speed: f64) -> String {
    let speed = sanitize_ui_speed(speed);
    if (speed - speed.round()).abs() < f64::EPSILON {
        format!("{}×", speed.round() as i64)
    } else {
        let text = format!("{speed:.2}").trim_end_matches('0').to_string();
        format!("{text}×")
    }
}

/// Frame duration at a playback rate: the media's frame interval divided
/// by the rate the sidecars actually deliver frames at.
fn scaled_frame_dur(info: &MediaInfo, speed: f64) -> Duration {
    info.frame_duration().div_f64(sanitize_ui_speed(speed))
}

/// Volume to push to a freshly opened audio sink: the chosen level, or
/// silence while muted. (Opening a new file while muted used to play at
/// the pre-mute level because only `self.volume` was applied.)
fn effective_volume(volume: f32, muted: bool) -> f32 {
    if muted {
        0.0
    } else if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Whether `path` is an `.m3u` / `.m3u8` playlist (by extension).
fn is_playlist_path(path: &Path) -> bool {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .map(|e| e == "m3u" || e == "m3u8")
        .unwrap_or(false)
}

/// Whether `path` looks like a subtitle sidecar (by extension).
fn is_subtitle_path(path: &Path) -> bool {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .map(|e| matches!(e.as_str(), "srt" | "vtt" | "ass" | "ssa"))
        .unwrap_or(false)
}

/// A permutation of `0..len` from a Fisher–Yates shuffle driven by a
/// xorshift64* PRNG seeded with `seed` (no `rand` dependency for one
/// shuffle). `result[new_pos]` is the old index now at `new_pos`.
/// Deterministic for a given seed, which the tests rely on.
fn shuffled_indices(len: usize, seed: u64) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..len).collect();
    if len < 2 {
        return indices;
    }
    // xorshift64* — decorrelate a possibly small/round seed first.
    let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    if state == 0 {
        state = 0x2545_F491_4F6C_DD1D;
    }
    let mut next_u64 = move || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    for i in (1..len).rev() {
        let j = (next_u64() % (i as u64 + 1)) as usize;
        indices.swap(i, j);
    }
    indices
}

/// Non-cryptographic seed for queue shuffles: wall-clock nanos mixed with
/// the process id and a monotonic counter, so consecutive shuffles differ
/// even within the same nanosecond tick.
fn shuffle_seed() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    nanos ^ ((std::process::id() as u64) << 32) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// Number of frames that should have been displayed `session_secs` after the
/// current decoder session began (0 for a non-positive frame duration).
fn frames_due(session_secs: f64, frame_secs: f64) -> u64 {
    if frame_secs <= 0.0 || !session_secs.is_finite() {
        return 0;
    }
    (session_secs / frame_secs).max(0.0) as u64
}

/// Format seconds as `M:SS` or `H:MM:SS`.
fn fmt_secs(secs: f64) -> String {
    if !secs.is_finite() {
        return "0:00".to_string();
    }
    let secs = secs.max(0.0) as u64;
    let (h, m, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Pick which discovered subtitle track to auto-select for `media`, using
/// the same encoding as `sub_selected` (0 = off, else index + 1).
///
/// Only tracks belonging to this media file qualify (exact stem, or
/// `<stem>.<something>`); unrelated subtitles that merely share the folder
/// stay in the picker but are never auto-selected.
fn subtitle_auto_select(media: &Path, tracks: &[SubtitleTrack]) -> usize {
    let stem = media
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if stem.is_empty() {
        return 0;
    }
    let prefixed = format!("{stem}.");
    for (i, track) in tracks.iter().enumerate() {
        if track.stream_index.is_some() {
            continue; // embedded tracks have their own auto-select rule
        }
        let track_stem = track
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if track_stem == stem || track_stem.starts_with(&prefixed) {
            return i + 1;
        }
    }
    0
}

/// Normalise a typed/pasted path: trim whitespace and one pair of wrapping
/// double quotes (Explorer's "Copy as path" produces those).
fn clean_path_input(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

/// Whether a status-bar message reports a failure (coloured accordingly in
/// the top bar instead of the neutral status grey).
fn status_is_error(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    [
        "failed",
        "error",
        "unavailable",
        "not found",
        "not a file",
        "no playable",
        "invalid",
        "could not",
        "missing",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// Whether an audio player that reports itself finished actually died
/// early (vs. reaching the natural end of the media).
fn audio_died_early(finished: bool, position: f64, total: f64) -> bool {
    finished && (total <= 0.0 || position < total - 0.5)
}

/// Seek-scrub state machine for the timeline slider.
///
/// While the user drags (or keyboard-adjusts) the slider, `scrub` holds the
/// displayed position so the advancing playback clock doesn't fight the
/// pointer. Returns the seek target once, when the drag ends or focus
/// leaves the slider after a keyboard adjustment.
/// `slider` is the slider's current value; `elapsed` the live position.
#[allow(clippy::too_many_arguments)]
fn scrub_commit(
    scrub: &mut Option<f64>,
    slider: f64,
    elapsed: f64,
    dragging: bool,
    changed: bool,
    focused: bool,
    drag_stopped: bool,
) -> Option<f64> {
    if dragging || changed {
        *scrub = Some(slider);
    }
    let released = drag_stopped || (*scrub == Some(slider) && !focused && !dragging);
    if released {
        if let Some(target) = scrub.take() {
            if (target - elapsed).abs() > 0.05 {
                return Some(target);
            }
        }
    }
    None
}

/// Shorten `s` to at most `max_chars` characters, preferring a word
/// boundary and ending with `…` when anything was cut.
fn ellipsize(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars || max_chars == 0 {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1); // room for the ellipsis
    let mut cut: String = s.chars().take(keep).collect();
    if let Some(split) = cut.rfind(|c: char| c.is_whitespace()) {
        // Only bother with a word boundary when it keeps most of the text.
        if split >= keep / 2 {
            cut.truncate(split);
        }
    }
    format!("{}…", cut.trim_end())
}

/// Lowercase search haystack for one entry (title, genres, year), built
/// once per library reload — see [`App::refresh_library`].
fn search_haystack(entry: &MediaEntry) -> String {
    let mut hay = entry.title.to_lowercase();
    for g in &entry.genres {
        hay.push('\n');
        hay.push_str(&g.to_lowercase());
    }
    if let Some(year) = entry.year {
        hay.push('\n');
        hay.push_str(&year.to_string());
    }
    hay
}

/// Whether decoded poster dimensions are unreasonably large for cover art
/// (guards the poster worker against a multi-megapixel stray image in a media
/// folder costing a huge decode+thumbnail on every scroll pass).
fn poster_too_large(width: u32, height: u32) -> bool {
    let pixels = (width as u64).saturating_mul(height as u64);
    width.max(height) > 8000 || pixels > 32_000_000
}

/// Minimum playback position (seconds) worth resuming from.
const RESUME_MIN_SECS: f64 = 5.0;
/// Positions within this many seconds of the end count as finished.
const RESUME_END_MARGIN_SECS: f64 = 15.0;

/// Where to resume a file: the saved position only counts past the opening
/// seconds and comfortably before the end of the media.
fn resume_position(saved: Option<f64>, total: f64) -> Option<f64> {
    let saved = saved?;
    if !saved.is_finite() || saved < RESUME_MIN_SECS {
        return None;
    }
    if total > 0.0 && saved >= total - RESUME_END_MARGIN_SECS {
        return None;
    }
    Some(saved)
}

/// Resume position to store for the current playback (None = clear it):
/// early positions and finished/near-end positions are not worth resuming.
fn progress_to_save(elapsed: f64, total: f64, ended: bool) -> Option<f64> {
    if ended || !elapsed.is_finite() || elapsed < RESUME_MIN_SECS {
        return None;
    }
    if total > 0.0 && elapsed >= total - RESUME_END_MARGIN_SECS {
        return None;
    }
    Some(elapsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_due_counts_from_session_start_not_absolute_position() {
        let frame = 1.0 / 30.0;
        assert_eq!(frames_due(0.0, frame), 0);
        // One second after the (seek) restart only ~30 frames are due.
        assert_eq!(frames_due(1.0, frame), 30);
        // A 60s absolute position must not make a fresh session drain 1800
        // frames: pacing uses `now - anchor`, which is 0 right after a seek.
        let mut app = App::default();
        app.paused_at = 60.0;
        app.anchor = 60.0;
        app.clock = Some(Instant::now());
        let session = (app.elapsed_secs() - app.anchor).max(0.0);
        assert!(session < 0.5, "session restarts at the seek target, got {session}");
        assert!(frames_due(session, frame) <= 15);
    }

    #[test]
    fn frames_due_handles_bad_frame_duration() {
        assert_eq!(frames_due(5.0, 0.0), 0);
        assert_eq!(frames_due(5.0, f64::NAN), 0);
        assert_eq!(frames_due(f64::NAN, 1.0 / 30.0), 0);
    }

    #[test]
    fn card_helpers_format_titles_and_facts() {
        assert_eq!(initials_of("Sample Film (Oxide Test)"), "SF");
        assert_eq!(initials_of("  "), "?");
        let entry = MediaEntry {
            title: "Sample Film".into(),
            year: Some(2024),
            duration_secs: Some(5.0),
            has_video: true,
            height: 360,
            ..MediaEntry::default()
        };
        assert_eq!(card_facts(&entry), "2024 · 0:05 · 360p");
    }

    #[test]
    fn fmt_secs_formats_minutes_and_hours() {
        assert_eq!(fmt_secs(0.0), "0:00");
        assert_eq!(fmt_secs(5.9), "0:05");
        assert_eq!(fmt_secs(65.0), "1:05");
        assert_eq!(fmt_secs(3725.0), "1:02:05");
    }

    #[test]
    fn scraper_window_lays_out_in_every_state() {
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        app.entries.clear();
        app.scrape_open = true;
        app.scrape_key = "test-key".to_string();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1100.0, 720.0),
            )),
            ..Default::default()
        };

        // Idle, no candidates: window renders with the disabled button + hint.
        let out = ctx.run(input.clone(), |ctx| app.scraper_window(ctx));
        assert!(!out.shapes.is_empty(), "scraper window painted something");

        // Idle with a candidate and a previous run's summary/notes.
        app.entries = vec![MediaEntry {
            path: PathBuf::from("C:/nonexistent/Film (2020).mkv"),
            kind: MediaKind::Movie,
            title: "Film (2020)".to_string(),
            ..MediaEntry::default()
        }];
        app.scrape_summary = "Scrape finished: 1 ok, 0 failed (1 entries)".to_string();
        app.scrape_failures = vec![("Film (2020)".to_string(), "poster: timeout".to_string())];
        let out = ctx.run(input.clone(), |ctx| app.scraper_window(ctx));
        assert!(!out.shapes.is_empty());
        assert_eq!(app.scrape_candidate_count(false), 1);
        assert_eq!(app.scrape_candidate_count(true), 1);

        // Running job: progress bar, current entry, Stop button branch.
        let (tx, rx) = std::sync::mpsc::channel();
        app.scrape_job = Some(ScrapeJob {
            rx,
            total: 3,
            finished: 1,
            ok: 1,
            failed: 0,
            current: "2/3 — Film (2020)".to_string(),
            cancel: Arc::new(AtomicBool::new(false)),
        });
        let out = ctx.run(input, |ctx| app.scraper_window(ctx));
        assert!(!out.shapes.is_empty());
        drop(tx);
        app.scrape_job = None;
    }

    /// Tiny loopback TMDB mock used by the UI worker test.
    struct UiMock {
        base: String,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for UiMock {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    impl UiMock {
        fn start() -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock");
            listener.set_nonblocking(true).expect("nonblocking");
            let addr = listener.local_addr().expect("mock addr");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_worker = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !stop_worker.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                            let path = head
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/");
                            let (status, ctype, body): (u16, &str, Vec<u8>) =
                                if path.starts_with("/3/search/movie") {
                                    (200, "application/json", br#"{"results":[{"id":329865,"title":"Arrival","original_title":"Arrival","release_date":"2016-11-10","popularity":80.0,"vote_average":7.6}]}"#.to_vec())
                                } else if path.starts_with("/3/movie/329865") {
                                    (200, "application/json", br#"{"id":329865,"imdb_id":"tt2543164","title":"Arrival","original_title":"Arrival","overview":"A linguist tries to communicate with visitors.","tagline":"Why are they here?","release_date":"2016-11-10","runtime":116,"vote_average":7.6,"vote_count":15000,"poster_path":"/arrival.jpg","backdrop_path":"/arrival-bg.jpg","genres":[{"name":"Science Fiction"},{"name":"Drama"}],"credits":{"cast":[{"name":"Amy Adams","order":0}],"crew":[{"name":"Denis Villeneuve","job":"Director"}]}}"#.to_vec())
                                } else if path.starts_with("/t/p/w780/arrival.jpg") {
                                    (200, "image/jpeg", b"POSTER".to_vec())
                                } else if path.starts_with("/t/p/w1280/arrival-bg.jpg") {
                                    (200, "image/jpeg", b"FANART".to_vec())
                                } else {
                                    (404, "application/json", br#"{"status_message":"not found"}"#.to_vec())
                                };
                            let reason = if status == 200 { "OK" } else { "Not Found" };
                            let _ = write!(
                                stream,
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(&body);
                            let _ = stream.flush();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            UiMock {
                base: format!("http://{addr}"),
                stop,
                handle: Some(handle),
            }
        }
    }

    #[test]
    fn scrape_worker_updates_library_entry_and_reports_finish() {
        let mock = UiMock::start();
        // The worker reads endpoint overrides from the environment (dev/test hook).
        std::env::set_var("OXIDE_TMDB_API_BASE", format!("{}/3", mock.base));
        std::env::set_var("OXIDE_TMDB_IMAGE_BASE", format!("{}/t/p", mock.base));
        std::env::remove_var("TMDB_API_KEY");

        let dir = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("Arrival (2016).mkv");
        std::fs::write(&media, b"x").expect("touch media");
        let entry = MediaEntry {
            path: media.clone(),
            kind: MediaKind::Movie,
            title: "Arrival (2016)".to_string(),
            ..MediaEntry::default()
        };

        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        app.entries = vec![entry.clone()];
        app.scrape_key = "ui-test-key".to_string();
        app.scrape_nfo = true;
        app.scrape_poster = true;
        app.scrape_fanart = true;
        app.scrape_missing_only = false;
        assert_eq!(app.scrape_candidate_count(false), 1);
        assert_eq!(app.scrape_candidate_count(true), 1, "no poster/NFO yet → candidate");

        let ctx = egui::Context::default();
        app.start_scrape(vec![entry.clone()], &ctx);
        assert!(app.scrape_job.is_some(), "job started");
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.scrape_job.is_some() && Instant::now() < deadline {
            app.step_scraper(&ctx);
            std::thread::sleep(Duration::from_millis(10));
        }
        std::env::remove_var("OXIDE_TMDB_API_BASE");
        std::env::remove_var("OXIDE_TMDB_IMAGE_BASE");

        assert!(app.scrape_job.is_none(), "worker finished in time");
        assert!(app.scrape_failures.is_empty(), "failures: {:?}", app.scrape_failures);
        assert!(
            app.scrape_summary.contains("Scrape finished: 1 ok, 0 failed"),
            "summary: {}",
            app.scrape_summary
        );
        assert!(app.status.contains("1 ok"), "status: {}", app.status);

        // The library row received the scraped metadata.
        let stored = app
            .library
            .as_ref()
            .expect("library")
            .find_by_path(&media)
            .expect("lookup")
            .expect("row stored");
        assert_eq!(stored.title, "Arrival");
        assert_eq!(stored.year, Some(2016));
        assert_eq!(stored.tmdb_id, Some(329865));
        assert_eq!(stored.rating, Some(7.6));
        assert_eq!(stored.runtime_secs, Some(116 * 60));
        assert_eq!(stored.genres, vec!["Science Fiction", "Drama"]);
        assert!(stored.scraped_at > 0);

        // Sidecars landed next to the media file, and the refreshed library
        // shows the canonical title and scrape id.
        assert!(dir.path().join("Arrival (2016).nfo").is_file());
        assert!(dir.path().join("Arrival (2016)-poster.jpg").is_file());
        assert!(dir.path().join("Arrival (2016)-fanart.jpg").is_file());
        let refreshed = app
            .entries
            .iter()
            .find(|e| e.path == media)
            .expect("entry refreshed");
        assert_eq!(refreshed.title, "Arrival");
        assert_eq!(refreshed.tmdb_id, Some(329865));

        // Now that a poster and NFO exist, the "missing only" scope skips it.
        assert_eq!(app.scrape_candidate_count(true), 0);
    }

    #[test]
    fn pure_ui_helpers_behave() {
        // Path cleanup: surrounding quotes (Explorer "Copy as path") and
        // whitespace go, everything else stays.
        assert_eq!(clean_path_input("  \"C:\\a b.mp4\"  "), "C:\\a b.mp4");
        assert_eq!(clean_path_input("C:\\a.mp4"), "C:\\a.mp4");
        assert_eq!(clean_path_input("\"unterminated"), "\"unterminated");

        // Status colouring keywords.
        assert!(status_is_error("Seek error: boom"));
        assert!(status_is_error("Library unavailable: locked"));
        assert!(!status_is_error("Playing sample.mp4"));

        // fmt_secs survives non-finite input.
        assert_eq!(fmt_secs(f64::NAN), "0:00");
        assert_eq!(fmt_secs(f64::INFINITY), "0:00");

        // Dead-audio detection: finished at the end is fine, mid-stream is not.
        assert!(!audio_died_early(false, 1.0, 100.0));
        assert!(!audio_died_early(true, 99.8, 100.0));
        assert!(audio_died_early(true, 12.0, 100.0));
        assert!(audio_died_early(true, 12.0, 0.0), "unknown total: treat as early");

        // Poster size guard.
        assert!(poster_too_large(9000, 100));
        assert!(poster_too_large(6000, 6000));
        assert!(!poster_too_large(780, 1170));

        // Window title follows playback state.
        assert_eq!(window_title_for(None), "Oxide");

        // Ellipsising keeps the character budget and the ellipsis.
        assert_eq!(ellipsize("short", 52), "short");
        let long = ellipsize("a very long title with several words in it", 20);
        assert!(long.ends_with('…'), "got {long}");
        assert!(long.chars().count() <= 20, "got {long}");
    }

    #[test]
    fn card_facts_include_rating_when_known() {
        let entry = MediaEntry {
            title: "Rated".into(),
            year: Some(2024),
            rating: Some(8.16),
            duration_secs: Some(5.0),
            has_video: true,
            height: 360,
            ..MediaEntry::default()
        };
        assert_eq!(card_facts(&entry), "★ 8.2 · 2024 · 0:05 · 360p");
    }

    #[test]
    fn resolution_labels_use_exact_dims_and_width_class() {
        // Regression: scope encodes were labelled by height alone
        // (1920x800 -> "800p", 1280x544 -> "544p").
        assert_eq!(resolution_class(1920, 800), "1080p");
        assert_eq!(resolution_class(1920, 1080), "1080p");
        assert_eq!(resolution_class(1920, 1040), "1080p");
        assert_eq!(resolution_class(1280, 544), "720p");
        assert_eq!(resolution_class(1280, 720), "720p");
        assert_eq!(resolution_class(3840, 2160), "2160p");
        assert_eq!(resolution_class(2560, 1440), "1440p");
        assert_eq!(resolution_class(640, 360), "360p");
        assert_eq!(resolution_class(1080, 1920), "1080p", "portrait: long edge rules");
        assert_eq!(resolution_class(0, 360), "360p", "width unknown: height fallback");
        assert_eq!(resolution_class(352, 240), "240p", "tiny: short side");

        let scope = MediaEntry {
            title: "Scope Film".into(),
            width: 1920,
            height: 800,
            has_video: true,
            ..MediaEntry::default()
        };
        let tooltip = card_tooltip(&scope);
        assert!(tooltip.contains("1920×800"), "tooltip exact dims: {tooltip}");
        assert!(!tooltip.contains("800p"), "tooltip must not claim 800p: {tooltip}");
        assert!(card_facts(&scope).ends_with("1080p"), "facts: {}", card_facts(&scope));
    }

    #[test]
    fn subtitle_auto_select_only_matches_own_stem() {
        let media = Path::new("C:/Films/My Movie (2020).mkv");
        let track = |name: &str| SubtitleTrack {
            path: PathBuf::from(name),
            label: name.to_string(),
            stream_index: None,
        };
        // Unrelated folder subtitle ranked first: must NOT auto-select.
        let tracks = vec![track("Other Film.srt"), track("Another.srt")];
        assert_eq!(subtitle_auto_select(media, &tracks), 0);
        // Stem + language suffix qualifies.
        let tracks = vec![track("Other Film.srt"), track("My Movie (2020).eng.srt")];
        assert_eq!(subtitle_auto_select(media, &tracks), 2);
        // Exact stem qualifies (and wins by being the first match listed).
        let tracks = vec![track("My Movie (2020).srt"), track("My Movie (2020).eng.srt")];
        assert_eq!(subtitle_auto_select(media, &tracks), 1);
        assert_eq!(subtitle_auto_select(media, &[]), 0);
        // Embedded tracks are never auto-selected by the external rule
        // (they follow the default/forced disposition rule instead), even
        // though their path is the media file itself.
        let embedded = vec![SubtitleTrack {
            path: media.to_path_buf(),
            label: "Embedded · eng · subrip".to_string(),
            stream_index: Some(2),
        }];
        assert_eq!(subtitle_auto_select(media, &embedded), 0);
    }

    #[test]
    fn scrub_commit_waits_for_release_then_fires_once() {
        let mut scrub: Option<f64> = None;
        // Dragging: scrub position tracks the slider, no seek yet.
        assert_eq!(scrub_commit(&mut scrub, 30.0, 10.0, true, true, true, false), None);
        assert_eq!(scrub, Some(30.0));
        // Still dragging, clock advanced underneath: no seek.
        assert_eq!(scrub_commit(&mut scrub, 32.0, 11.0, true, true, true, false), None);
        // Release: seek to the dropped position, exactly once.
        assert_eq!(scrub_commit(&mut scrub, 32.0, 11.0, false, false, true, true), Some(32.0));
        assert_eq!(scrub, None);
        // Nothing pending: no repeat seek.
        assert_eq!(scrub_commit(&mut scrub, 12.0, 12.0, false, false, true, false), None);

        // Keyboard path: changed while focused (no commit), commit when
        // focus leaves the slider.
        let mut scrub: Option<f64> = None;
        assert_eq!(scrub_commit(&mut scrub, 15.0, 10.0, false, true, true, false), None);
        assert_eq!(scrub_commit(&mut scrub, 15.0, 10.5, false, false, false, false), Some(15.0));
    }

    #[test]
    fn app_icon_is_a_rounded_play_button() {
        let icon = app_icon();
        assert_eq!((icon.width, icon.height), (64, 64));
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        let px = |x: u32, y: u32| {
            let i = ((y * 64 + x) * 4) as usize;
            (
                icon.rgba[i],
                icon.rgba[i + 1],
                icon.rgba[i + 2],
                icon.rgba[i + 3],
            )
        };
        assert_eq!(px(0, 0).3, 0, "corner is transparent (rounded)");
        assert_eq!(px(32, 32), (245, 246, 255, 255), "centre is the play triangle");
        assert_ne!(px(10, 32), (245, 246, 255, 255), "left of the triangle is the gradient");
    }

    #[test]
    fn card_title_galley_fits_two_lines() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(400.0, 300.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let galley = title_galley(
                    ui.painter(),
                    "An Extremely Long Movie Title That Goes On And On And On (Director's Cut)",
                    CARD_W - 4.0,
                );
                assert!(
                    galley.rows.len() <= 2,
                    "rows: {}",
                    galley.rows.len()
                );
                let short = title_galley(ui.painter(), "Short", CARD_W - 4.0);
                assert_eq!(short.rows.len(), 1);
            });
        });
    }

    #[test]
    fn dropped_media_file_opens_for_playback() {
        let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tools")
            .join("testMedia")
            .join("sample.mp4");
        assert!(sample.is_file(), "sample clip present at {}", sample.display());
        let mut app = App::default();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1100.0, 720.0),
            )),
            dropped_files: vec![egui::DroppedFile {
                path: Some(sample.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| app.handle_dropped_files(ctx));
        assert!(
            matches!(app.surface, Surface::Video),
            "dropping the sample opens the video surface (status: {})",
            app.status
        );
        assert!(app.info.is_some());
        app.stop_playback();
    }

    #[test]
    fn background_scan_populates_library_without_blocking() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tools")
            .join("testMedia")
            .join("sample.mp4");
        std::fs::copy(&sample, dir.path().join("sample.mp4")).expect("copy clip fixture");

        // Point the app at a throwaway database file (the worker opens its
        // own connection to the same path, like the real app).
        let mut app = App::default();
        app.library_path = dir.path().join("library.db");
        app.library = Some(Library::open(&app.library_path.clone()).expect("temp library"));
        app.refresh_library();
        assert!(app.entries.is_empty());

        app.scan_folder(dir.path());
        assert!(app.scan_job.is_some(), "scan runs as a background job");

        let deadline = Instant::now() + Duration::from_secs(20);
        while app.scan_job.is_some() && Instant::now() < deadline {
            app.step_scan();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.scan_job.is_none(), "scan finished in time");
        assert!(app.status.contains("1 added"), "status: {}", app.status);
        assert_eq!(app.entries.len(), 1, "entry refreshed into the library");
        assert_eq!(app.folders, vec![dir.path().to_path_buf()]);
    }

    #[test]
    fn library_ui_renders_filtered_empty_and_full_states() {
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        {
            let lib = app.library.as_mut().expect("library");
            for e in [
                MediaEntry {
                    path: PathBuf::from("C:/v/Bravo.mkv"),
                    title: "Bravo".into(),
                    year: Some(2001),
                    ..MediaEntry::default()
                },
                MediaEntry {
                    path: PathBuf::from("C:/v/Alpha.mkv"),
                    title: "Alpha".into(),
                    year: Some(1999),
                    ..MediaEntry::default()
                },
            ] {
                let mut e = e;
                lib.upsert(&mut e).expect("seed entry");
            }
        }
        app.refresh_library();
        // DB reload returns title order (Alpha, Bravo); the cache must agree
        // and stay stable across calls within one library version.
        assert_eq!(app.entries[0].title, "Alpha");
        assert_eq!(app.display_order(), &[0, 1][..]);
        assert_eq!(app.display_order().to_vec(), vec![0, 1], "cached order is stable");
        assert_eq!(app.order_cache_version, app.library_version);

        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1100.0, 720.0),
            )),
            ..Default::default()
        };
        let render = |app: &mut App, ctx: &egui::Context, input: &egui::RawInput| {
            let out = ctx.run(input.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.library_ui(ui));
            });
            assert!(!out.shapes.is_empty(), "library painted something");
        };
        render(&mut app, &ctx, &input);

        // No-match search state (with Clear search affordance).
        app.search = "zzz-no-such-title".into();
        render(&mut app, &ctx, &input);
        assert_eq!(
            (0..app.entries.len())
                .filter(|&i| app.entry_visible(i, "zzz-no-such-title", None, false))
                .count(),
            0
        );
        assert!(app.entry_visible(1, "bravo", None, false), "haystack match");
        assert!(app.entry_visible(0, "1999", None, false), "year match via haystack");

        // Empty library state (fresh app over an empty in-memory library).
        let mut empty_app = App::default();
        empty_app.library = Some(Library::open_in_memory().expect("in-memory library"));
        empty_app.refresh_library();
        assert!(empty_app.entries.is_empty());
        render(&mut empty_app, &ctx, &input);
    }

    #[test]
    fn poster_cache_roundtrip_and_invalidation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let poster = dir.path().join("Film-poster.png");
        let cache_dir = dir.path().join("cache");
        image::RgbImage::from_pixel(80, 120, image::Rgb([220, 30, 40]))
            .save(&poster)
            .expect("write poster png");

        let first = load_thumb_cached(&poster, &cache_dir).expect("thumbnail decodes");
        assert_eq!((first.width, first.height), (80, 120));
        assert_eq!(first.rgb.len(), 80 * 120 * 3);
        // Solid red source survives JPEG encoding reasonably well.
        assert!(first.rgb[0] > 180, "red channel: {}", first.rgb[0]);
        assert!(first.rgb[1] < 90, "green channel: {}", first.rgb[1]);

        let cache_files: Vec<PathBuf> = std::fs::read_dir(&cache_dir)
            .expect("cache dir created")
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(cache_files.len(), 1, "one thumbnail cached: {cache_files:?}");
        assert!(read_thumb_cache(&cache_files[0]).is_some());

        // A corrupt cache entry must be ignored: the original is decoded
        // again and the cache entry repaired.
        std::fs::write(&cache_files[0], b"not a jpeg").expect("corrupt cache");
        let repaired = load_thumb_cached(&poster, &cache_dir).expect("recovers from bad cache");
        assert_eq!((repaired.width, repaired.height), (80, 120));
        assert!(read_thumb_cache(&cache_files[0]).is_some(), "cache rewritten");

        // Replacing the source with a differently sized image changes the
        // cache key (size/mtime), so the old thumbnail is not reused.
        image::RgbImage::from_pixel(300, 600, image::Rgb([20, 40, 220]))
            .save(&poster)
            .expect("replace poster");
        let second = load_thumb_cached(&poster, &cache_dir).expect("new thumbnail");
        assert!(second.height <= POSTER_THUMB_H && second.width <= POSTER_THUMB_W);
        assert_eq!(second.height, POSTER_THUMB_H, "tall art scales to bound height");
        assert!(second.rgb[2] > 160, "blue channel: {}", second.rgb[2]);
        let count = std::fs::read_dir(&cache_dir).expect("cache dir").count();
        assert_eq!(count, 2, "new source produced a second cache entry");
    }

    #[test]
    fn poster_worker_decodes_and_skips_stale_requests() {
        let dir = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("Film.mkv");
        std::fs::write(&media, b"x").expect("touch media");
        image::RgbImage::from_pixel(64, 96, image::Rgb([30, 180, 60]))
            .save(dir.path().join("Film-poster.png"))
            .expect("write poster");

        let ctx = egui::Context::default();
        let worker = PosterWorker::spawn(ctx, dir.path().join("cache"));
        worker.update(
            vec![media.clone()],
            vec![PosterRequest {
                media_path: media.clone(),
                generation: 7,
            }],
        );
        let result = worker
            .results
            .recv_timeout(Duration::from_secs(5))
            .expect("worker result");
        assert_eq!(result.generation, 7);
        match result.outcome {
            PosterOutcome::Ready {
                poster_path,
                width,
                height,
                rgb,
            } => {
                assert_eq!(poster_path, dir.path().join("Film-poster.png"));
                assert_eq!((width, height), (64, 96));
                assert_eq!(rgb.len(), 64 * 96 * 3);
            }
            PosterOutcome::Unavailable => panic!("expected Ready, got Unavailable"),
            PosterOutcome::Skipped => panic!("expected Ready, got Skipped"),
        }

        // A queued request whose card is no longer wanted is skipped without
        // touching the disk.
        let stale = dir.path().join("Gone.mkv");
        worker.update(
            vec![],
            vec![PosterRequest {
                media_path: stale.clone(),
                generation: 8,
            }],
        );
        let skipped = worker
            .results
            .recv_timeout(Duration::from_secs(5))
            .expect("skip result");
        assert_eq!(skipped.media_path, stale);
        assert_eq!(skipped.generation, 8);
        assert!(matches!(skipped.outcome, PosterOutcome::Skipped));
    }

    #[test]
    fn library_paints_cover_art_loaded_off_the_ui_thread() {
        let dir = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("Film.mkv");
        std::fs::write(&media, b"x").expect("touch media");
        image::RgbImage::from_pixel(120, 180, image::Rgb([40, 90, 200]))
            .save(dir.path().join("Film-poster.png"))
            .expect("write poster");

        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        app.poster_cache_dir = dir.path().join("cache");
        app.entries = vec![MediaEntry {
            path: media.clone(),
            title: "Film".into(),
            has_video: true,
            width: 1920,
            height: 1080,
            ..MediaEntry::default()
        }];
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(900.0, 600.0),
            )),
            ..Default::default()
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let _ = ctx.run(input.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.library_ui(ui));
            });
            if app.poster_textures.contains_key(&media) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            app.poster_textures.contains_key(&media),
            "worker decoded and uploaded the poster texture (status: {})",
            app.status
        );
        assert!(app.poster_pending.is_empty(), "pending marker cleared");
        assert_eq!(
            app.poster_paths.get(&media),
            Some(&Some(dir.path().join("Film-poster.png")))
        );
        // The thumbnail cache was populated for the next run.
        let cached = std::fs::read_dir(dir.path().join("cache"))
            .expect("cache dir")
            .flatten()
            .count();
        assert_eq!(cached, 1, "one disk-cached thumbnail");
    }

    #[test]
    fn resume_positions_only_apply_inside_the_film() {
        // Short/early positions are not worth resuming.
        assert_eq!(resume_position(None, 7200.0), None);
        assert_eq!(resume_position(Some(2.0), 7200.0), None);
        assert_eq!(resume_position(Some(f64::NAN), 7200.0), None);
        // Mid-film positions resume.
        assert_eq!(resume_position(Some(1200.0), 7200.0), Some(1200.0));
        assert_eq!(resume_position(Some(1200.0), 0.0), Some(1200.0));
        // Near the end counts as finished: start over instead.
        assert_eq!(resume_position(Some(7190.0), 7200.0), None);
        // Short clips never resume.
        assert_eq!(resume_position(Some(5.0), 10.0), None);

        // Saving: same thresholds, plus ended always clears.
        assert_eq!(progress_to_save(1200.0, 7200.0, false), Some(1200.0));
        assert_eq!(progress_to_save(2.0, 7200.0, false), None);
        assert_eq!(progress_to_save(7190.0, 7200.0, false), None);
        assert_eq!(progress_to_save(1200.0, 7200.0, true), None);
        assert_eq!(progress_to_save(f64::NAN, 7200.0, false), None);
        assert_eq!(progress_to_save(1200.0, 0.0, false), Some(1200.0));
    }

    #[test]
    fn subtitle_delay_shifts_the_active_cue() {
        use oxide_core::decode::subtitle::Cue;
        let mut app = App::default();
        app.sub_cues = vec![Cue {
            start: Duration::from_secs(10),
            end: Duration::from_secs(12),
            text: "Hello".into(),
        }];
        app.paused_at = 11.0; // clock None: elapsed_secs == paused_at
        app.clock = None;
        assert!(app.active_cue().is_some());
        // Positive delay shows cues later.
        app.adjust_subtitle_delay(2.0);
        assert_eq!(app.sub_delay_secs, 2.0);
        assert!(app.active_cue().is_none(), "cue moved to 12..14 s");
        app.paused_at = 12.5;
        assert_eq!(app.active_cue().map(|c| c.text.as_str()), Some("Hello"));
        // Negative delay shows cues earlier.
        app.sub_delay_secs = 0.0;
        app.adjust_subtitle_delay(-2.0);
        app.paused_at = 8.5;
        assert_eq!(app.active_cue().map(|c| c.text.as_str()), Some("Hello"));
        // Delay snaps to 0.1 s and clamps to +/-60 s; -0.0 normalises.
        app.adjust_subtitle_delay(100.0);
        assert_eq!(app.sub_delay_secs, 60.0);
        app.adjust_subtitle_delay(-200.0);
        assert_eq!(app.sub_delay_secs, -60.0);
        app.adjust_subtitle_delay(60.0);
        assert_eq!(app.sub_delay_secs, 0.0);
        assert!(app.sub_delay_secs.is_sign_positive(), "no -0.0");
    }

    #[test]
    fn library_queue_follows_visible_display_order() {
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        let entry = |path: &str, title: &str, kind: MediaKind| MediaEntry {
            path: PathBuf::from(path),
            title: title.into(),
            kind,
            ..MediaEntry::default()
        };
        app.entries = vec![
            entry("C:/v/Bravo.mkv", "Bravo", MediaKind::Movie),
            entry("C:/v/Alpha.mkv", "Alpha", MediaKind::Movie),
            entry("C:/v/Tune.flac", "Tune", MediaKind::Audio),
        ];
        app.library_version = app.library_version.wrapping_add(1);
        app.search_index.clear();

        // Sorted by title: Alpha, Bravo, Tune. Clicking Bravo queues all three
        // with Bravo at index 1.
        let (queue, start) = app.library_queue_for(Path::new("C:/v/Bravo.mkv"));
        assert_eq!(
            queue,
            vec![
                PathBuf::from("C:/v/Alpha.mkv"),
                PathBuf::from("C:/v/Bravo.mkv"),
                PathBuf::from("C:/v/Tune.flac"),
            ]
        );
        assert_eq!(start, 1);

        // Filters (kind + search) narrow the queue and the start index.
        app.kind_filter = Some(MediaKind::Movie);
        app.search = "bravo".into();
        let (queue, start) = app.library_queue_for(Path::new("C:/v/Bravo.mkv"));
        assert_eq!(queue, vec![PathBuf::from("C:/v/Bravo.mkv")]);
        assert_eq!(start, 0);
    }

    #[test]
    fn queue_navigates_between_dropped_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tools")
            .join("testMedia")
            .join("sample.mp4");
        let first = dir.path().join("First.mp4");
        let second = dir.path().join("Second.mp4");
        std::fs::copy(&sample, &first).expect("copy first clip");
        std::fs::copy(&sample, &second).expect("copy second clip");

        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        let ctx = egui::Context::default();
        app.open_queued(&ctx, vec![first.clone(), second.clone()], 0);
        assert!(matches!(app.surface, Surface::Video), "status: {}", app.status);
        assert_eq!(app.queue_pos, 0);

        app.play_next(&ctx);
        assert_eq!(app.queue_pos, 1);
        assert_eq!(
            app.info.as_ref().map(|i| i.path.clone()),
            Some(second.clone()),
            "status: {}",
            app.status
        );
        assert!(matches!(app.surface, Surface::Video));

        // Near the start, Previous goes back to the prior queue item.
        app.play_prev(&ctx);
        assert_eq!(app.queue_pos, 0);
        assert_eq!(app.info.as_ref().map(|i| i.path.clone()), Some(first.clone()));
        app.stop_playback();

        // Dropping several files queues them in order.
        let input = egui::RawInput {
            dropped_files: vec![
                egui::DroppedFile {
                    path: Some(first.clone()),
                    ..Default::default()
                },
                egui::DroppedFile {
                    path: Some(second.clone()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| app.handle_dropped_files(ctx));
        assert_eq!(app.queue, vec![first, second]);
        assert_eq!(app.queue_pos, 0);
        app.stop_playback();
    }

    fn sample_clip() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tools")
            .join("testMedia")
            .join("sample.mp4")
    }

    #[test]
    fn failed_next_keeps_current_playback_and_real_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sample = sample_clip();
        let missing = dir.path().join("Missing.mp4");
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        let ctx = egui::Context::default();
        app.open_queued(&ctx, vec![sample.clone(), missing], 0);
        assert!(matches!(app.surface, Surface::Video), "status: {}", app.status);
        assert!(app.playing);

        app.play_next(&ctx);
        assert_eq!(
            app.info.as_ref().map(|i| i.path.clone()),
            Some(sample),
            "current item stays loaded"
        );
        assert_eq!(app.queue_pos, 0, "queue position stays on current item");
        assert!(matches!(app.surface, Surface::Video));
        assert!(app.playing, "current playback keeps running");
        assert!(
            app.status.contains("Not a file"),
            "real failure kept: {}",
            app.status
        );
        assert!(
            !app.status.contains("No next item"),
            "generic message not used: {}",
            app.status
        );
        app.stop_playback();
    }

    #[test]
    fn auto_advance_failure_keeps_ended_session_and_real_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sample = sample_clip();
        let missing = dir.path().join("Missing.mp4");
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        let ctx = egui::Context::default();
        app.open_queued(&ctx, vec![sample.clone(), missing], 0);
        assert!(matches!(app.surface, Surface::Video), "status: {}", app.status);

        app.finish_playback(&ctx);
        assert!(app.ended);
        assert!(!app.playing);
        assert_eq!(
            app.info.as_ref().map(|i| i.path.clone()),
            Some(sample),
            "ended item stays on screen for replay"
        );
        assert_eq!(app.queue_pos, 0);
        assert!(
            app.status.contains("Playback ended") && app.status.contains("Not a file"),
            "keeps the real failure: {}",
            app.status
        );
        app.stop_playback();
    }

    #[test]
    fn explicit_stop_clears_queue() {
        let sample = sample_clip();
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        let ctx = egui::Context::default();
        app.open_queued(&ctx, vec![sample.clone(), sample], 0);
        assert!(matches!(app.surface, Surface::Video), "status: {}", app.status);

        app.stop_from_user();
        assert!(matches!(app.surface, Surface::Idle));
        assert!(app.info.is_none());
        assert!(app.queue.is_empty());
        assert_eq!(app.queue_pos, 0);
    }

    #[test]
    fn audio_now_playing_cover_loads_via_worker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("Tune.flac");
        std::fs::write(&media, b"x").expect("touch media");
        image::RgbImage::from_pixel(100, 100, image::Rgb([30, 160, 90]))
            .save(dir.path().join("Tune-poster.png"))
            .expect("write poster");

        let ctx = egui::Context::default();
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        app.poster_cache_dir = dir.path().join("cache");
        app.last_ctx = ctx.clone();
        app.surface = Surface::Audio;
        app.info = Some(MediaInfo::empty(&media));

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            app.step_posters(&ctx);
            app.drive_playback_posters();
            if app.poster_textures.contains_key(&media) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            app.poster_textures.contains_key(&media),
            "worker decoded the Now Playing cover"
        );
        assert!(app.poster_pending.is_empty());
        let cached = std::fs::read_dir(dir.path().join("cache"))
            .expect("cache dir")
            .flatten()
            .count();
        assert_eq!(cached, 1, "thumbnail cached on disk");
    }

    #[test]
    fn speed_helpers_and_effective_volume_behave() {
        assert_eq!(next_speed(1.0), 1.25);
        assert_eq!(next_speed(0.5), 0.75);
        assert_eq!(next_speed(2.0), 0.5, "wraps past the fastest preset");
        assert_eq!(next_speed(1.1), 1.25, "restored off-preset rounds up");
        assert_eq!(next_speed(f64::NAN), 1.25, "garbage sanitises to 1x first");
        assert_eq!(speed_label(1.0), "1×");
        assert_eq!(speed_label(1.25), "1.25×");
        assert_eq!(speed_label(0.50), "0.5×");
        assert_eq!(speed_label(2.0), "2×");
        assert_eq!(sanitize_ui_speed(0.0), 1.0);
        assert_eq!(sanitize_ui_speed(99.0), 4.0);

        // Muted sessions must open new files silently.
        assert_eq!(effective_volume(0.8, true), 0.0);
        assert_eq!(effective_volume(0.8, false), 0.8);
        assert_eq!(effective_volume(f32::NAN, false), 0.0);

        // Repeat cycles Off -> All -> One -> Off.
        assert_eq!(RepeatMode::Off.next(), RepeatMode::All);
        assert_eq!(RepeatMode::All.next(), RepeatMode::One);
        assert_eq!(RepeatMode::One.next(), RepeatMode::Off);

        // Subtitle drops are recognised by extension, case-insensitively.
        assert!(is_subtitle_path(Path::new("a/b/Clean.Ass")));
        assert!(is_subtitle_path(Path::new("a/b/x.SSA")));
        assert!(!is_subtitle_path(Path::new("a/b/movie.mp4")));
    }

    #[test]
    fn shuffle_permutation_is_deterministic_and_toggle_restores_order() {
        let perm = shuffled_indices(16, 42);
        let mut sorted = perm.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..16).collect::<Vec<_>>(), "still a permutation");
        assert_eq!(perm, shuffled_indices(16, 42), "same seed, same order");
        assert_ne!(perm, (0..16).collect::<Vec<_>>(), "actually shuffled");
        assert_eq!(shuffled_indices(1, 7), vec![0]);
        assert!(shuffled_indices(0, 7).is_empty());

        let queue: Vec<PathBuf> = (0..6).map(|i| PathBuf::from(format!("C:/v/{i}.mp4"))).collect();
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        app.queue = queue.clone();
        app.queue_pos = 2;
        app.shuffle_current_queue(1234);
        assert_eq!(app.queue.len(), 6);
        let mut shuffled_sorted = app.queue.clone();
        shuffled_sorted.sort();
        let mut original_sorted = queue.clone();
        original_sorted.sort();
        assert_eq!(shuffled_sorted, original_sorted, "same items, new order");
        assert_eq!(
            app.queue[app.queue_pos],
            queue[2],
            "current item stays current through the shuffle"
        );
        app.unshuffle_current_queue();
        assert_eq!(app.queue, queue, "original order restored");
        assert_eq!(app.queue_pos, 2, "and the current position with it");

        // Toggling via the public switch flips the flag both ways.
        app.toggle_shuffle();
        assert!(app.shuffle);
        assert!(app.shuffle_state.is_some());
        app.toggle_shuffle();
        assert!(!app.shuffle);
        assert_eq!(app.queue, queue);
        assert_eq!(app.queue_pos, 2);
    }

    #[test]
    fn paused_seek_and_speed_change_preserve_pause() {
        let sample = sample_clip();
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        let ctx = egui::Context::default();
        app.open_queued(&ctx, vec![sample], 0);
        assert!(matches!(app.surface, Surface::Video), "status: {}", app.status);
        let native_frame = app.info.as_ref().expect("info").frame_duration();

        // Pause, then seek: the seek must NOT resume playback.
        app.toggle_play();
        assert!(!app.playing && app.clock.is_none(), "paused");
        app.seek_to(1.0).expect("paused seek works");
        assert!(!app.playing, "still paused after seek");
        assert!(app.clock.is_none(), "clock still disarmed after paused seek");
        let pos = app.elapsed_secs();
        assert!(pos >= 1.0 && pos < 1.3, "paused at the seek target, got {pos}");
        assert!(
            app.audio.as_ref().map(|a| !a.is_playing()).unwrap_or(true),
            "audio sink stays paused"
        );

        // Speed change while paused: rate applies, pause and position hold.
        let before = app.elapsed_secs();
        app.set_speed(2.0).expect("speed change works");
        assert_eq!(app.speed, 2.0);
        assert!(!app.playing && app.clock.is_none(), "still paused after speed change");
        assert_eq!(
            app.audio.as_ref().map(|a| a.speed()),
            Some(2.0),
            "audio rate switched"
        );
        assert_eq!(
            app.frame_dur,
            native_frame.div_f64(2.0),
            "frame pacing scaled by the rate"
        );
        let after = app.elapsed_secs();
        assert!(
            (after - before).abs() < 0.35,
            "position continuous across speed change ({before} -> {after})"
        );

        // Back to 1x, then play from the paused seek should advance again.
        app.set_speed(1.0).expect("back to normal speed");
        assert_eq!(app.frame_dur, native_frame);
        app.stop_playback();
    }

    #[test]
    fn repeat_one_restarts_the_current_item_at_the_end() {
        let sample = sample_clip();
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        let ctx = egui::Context::default();
        app.open_queued(&ctx, vec![sample.clone()], 0);
        assert!(matches!(app.surface, Surface::Video), "status: {}", app.status);

        app.repeat_mode = RepeatMode::One;
        app.finish_playback(&ctx);
        assert!(!app.ended, "repeat-one clears the ended state");
        assert!(app.playing, "repeat-one plays again");
        assert_eq!(
            app.info.as_ref().map(|i| i.path.clone()),
            Some(sample),
            "same item restarted"
        );
        assert!(
            app.status.contains("Repeat one"),
            "status reports the repeat: {}",
            app.status
        );
        assert!(
            app.elapsed_secs() < 1.0,
            "restarted near the beginning, got {}",
            app.elapsed_secs()
        );
        app.stop_playback();
    }

    #[test]
    fn dropped_subtitle_file_loads_onto_the_playing_video() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sample = sample_clip();
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        let ctx = egui::Context::default();
        app.open_queued(&ctx, vec![sample.clone()], 0);
        assert!(matches!(app.surface, Surface::Video), "status: {}", app.status);

        let sub = dir.path().join("extra.ass");
        std::fs::write(
            &sub,
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.10,0:00:01.00,Default,,0,0,0,,Dropped cue\n",
        )
        .expect("write ass");
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1100.0, 720.0),
            )),
            dropped_files: vec![egui::DroppedFile {
                path: Some(sub),
                ..Default::default()
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| app.handle_dropped_files(ctx));
        assert_eq!(
            app.info.as_ref().map(|i| i.path.clone()),
            Some(sample),
            "the playing film is unchanged"
        );
        assert_ne!(app.sub_selected, 0, "dropped subtitle is selected");
        assert_eq!(app.sub_cues.len(), 1);
        assert_eq!(app.sub_cues[0].text, "Dropped cue");
        app.stop_playback();
    }

    #[test]
    fn continue_helpers_rank_in_progress_by_last_played() {
        let mut entries = vec![
            MediaEntry {
                path: PathBuf::from("C:/v/A.mkv"),
                title: "Alpha".into(),
                duration_secs: Some(6000.0),
                progress_secs: Some(3000.0),
                last_played_at: 100,
                ..MediaEntry::default()
            },
            MediaEntry {
                path: PathBuf::from("C:/v/B.mkv"),
                title: "Bravo".into(),
                duration_secs: Some(6000.0),
                progress_secs: Some(5990.0), // 10s from the end: inside the margin
                last_played_at: 900,
                ..MediaEntry::default()
            },
            MediaEntry {
                path: PathBuf::from("C:/v/C.mkv"),
                title: "Charlie".into(),
                duration_secs: Some(6000.0),
                progress_secs: Some(1200.0),
                last_played_at: 500,
                watched: false,
                ..MediaEntry::default()
            },
            MediaEntry {
                path: PathBuf::from("C:/v/D.mkv"),
                title: "Delta".into(),
                duration_secs: Some(6000.0),
                watched: true,
                ..MediaEntry::default()
            },
        ];
        entries[2].progress_secs = Some(120.0);
        assert!(in_progress(&entries[0]));
        assert!(!in_progress(&entries[1]), "near-end position is not resumable");
        assert!(in_progress(&entries[2]));
        assert!(!in_progress(&entries[3]), "watched with no position is finished");
        assert_eq!(progress_fraction(&entries[0]), Some(0.5));
        assert_eq!(progress_fraction(&entries[3]), None);
        // Most recently played first: Charlie (500) before Alpha (100).
        assert_eq!(continue_entry_indices(&entries), vec![2, 0]);
        // Facts line advertises state for tooltips/menus.
        assert!(card_facts(&entries[3]).starts_with("Watched"), "{}", card_facts(&entries[3]));
        assert!(card_facts(&entries[0]).starts_with("50% watched"), "{}", card_facts(&entries[0]));
    }

    #[test]
    fn natural_end_marks_watched_and_clears_progress() {
        let sample = sample_clip();
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        let ctx = egui::Context::default();
        app.open_queued(&ctx, vec![sample.clone()], 0);
        assert!(matches!(app.surface, Surface::Video), "status: {}", app.status);
        app.library
            .as_mut()
            .expect("library")
            .set_progress(&sample, 240.0)
            .expect("seed progress");

        app.finish_playback(&ctx);
        let lib = app.library.as_ref().expect("library");
        assert!(lib.is_watched(&sample).expect("watched readable"), "natural end marks watched");
        assert_eq!(lib.progress(&sample).expect("progress"), None, "resume point cleared");
        app.stop_playback();
    }

    #[test]
    fn library_ui_renders_continue_watching_shelf() {
        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        app.entries = vec![
            MediaEntry {
                path: PathBuf::from("C:/v/Halfway.mkv"),
                title: "Halfway Film".into(),
                duration_secs: Some(6000.0),
                progress_secs: Some(3000.0),
                last_played_at: 1000,
                ..MediaEntry::default()
            },
            MediaEntry {
                path: PathBuf::from("C:/v/Done.mkv"),
                title: "Done Film".into(),
                duration_secs: Some(6000.0),
                watched: true,
                ..MediaEntry::default()
            },
        ];
        app.search_index = app.entries.iter().map(search_haystack).collect();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1100.0, 720.0),
            )),
            ..Default::default()
        };
        let out = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.library_ui(ui));
        });
        assert!(!out.shapes.is_empty(), "library with shelf painted something");
        // The Continue filter narrows to the in-progress entry only.
        assert!(app.entry_visible(0, "", None, true), "in-progress visible under Continue");
        assert!(!app.entry_visible(1, "", None, true), "watched not under Continue");
    }

    #[test]
    fn dropped_playlist_expands_into_the_queue() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sample = sample_clip();
        let first = dir.path().join("a.mp4");
        let second = dir.path().join("b.mp4");
        std::fs::copy(&sample, &first).expect("copy first");
        std::fs::copy(&sample, &second).expect("copy second");
        let playlist = dir.path().join("list.m3u8");
        std::fs::write(
            &playlist,
            "#EXTM3U\n#EXTINF:5,First\na.mp4\n#EXTINF:5,Second\nb.mp4\n",
        )
        .expect("write playlist");

        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1100.0, 720.0),
            )),
            dropped_files: vec![egui::DroppedFile {
                path: Some(playlist),
                ..Default::default()
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| app.handle_dropped_files(ctx));
        assert_eq!(app.queue, vec![first, second], "playlist expanded in order");
        assert_eq!(app.queue_pos, 0);
        assert!(matches!(app.surface, Surface::Video), "status: {}", app.status);
        app.stop_playback();
    }

    #[test]
    fn embedded_default_subtitle_track_auto_selects_and_extracts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = decode::resolve().expect("ffmpeg resolves");
        let srt = sample_clip().with_file_name("sample.srt");
        let out = dir.path().join("with_subs.mkv");
        let status = std::process::Command::new(&bin.ffmpeg)
            .args(["-y", "-loglevel", "error", "-i"])
            .arg(sample_clip())
            .arg("-i")
            .arg(&srt)
            .args(["-map", "0", "-map", "1:0", "-c", "copy", "-c:s", "srt"])
            .args(["-metadata:s:s:0", "language=eng"])
            .args(["-disposition:s:0", "default"])
            .arg(&out)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "fixture mux succeeded");

        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        let ctx = egui::Context::default();
        app.open_queued(&ctx, vec![out.clone()], 0);
        assert!(matches!(app.surface, Surface::Video), "status: {}", app.status);
        let embedded_pos = app
            .sub_tracks
            .iter()
            .position(|t| t.stream_index.is_some())
            .expect("embedded track listed in the picker");
        assert!(
            app.sub_tracks[embedded_pos].label.starts_with("Embedded"),
            "label: {}",
            app.sub_tracks[embedded_pos].label
        );
        assert_eq!(
            app.sub_selected,
            embedded_pos + 1,
            "default-disposition embedded track auto-selected (no external match)"
        );
        assert_eq!(app.sub_cues.len(), 2, "embedded cues extracted: {status:?}");
        assert!(app.sub_cues[0].text.contains("Subtitle overlay test"));
        app.stop_playback();
    }

    #[test]
    fn gapless_audio_transition_advances_the_queue_without_ending() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tune = sample_clip().with_file_name("tune.flac");
        assert!(tune.is_file(), "flac fixture present at {}", tune.display());
        let first = dir.path().join("a.flac");
        let second = dir.path().join("b.flac");
        std::fs::copy(&tune, &first).expect("copy first");
        std::fs::copy(&tune, &second).expect("copy second");

        let mut app = App::default();
        app.library = Some(Library::open_in_memory().expect("in-memory library"));
        let ctx = egui::Context::default();
        app.open_queued(&ctx, vec![first, second.clone()], 0);
        assert!(matches!(app.surface, Surface::Audio), "status: {}", app.status);
        let total = app
            .info
            .as_ref()
            .and_then(|i| i.duration)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        assert!(total > 2.0, "fixture duration {total}");

        // Jump into the preload window; stepping should queue the successor
        // and hand over without ever entering the ended state.
        app.seek_to(total - 1.0).expect("seek near end");
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            app.step_playback(&ctx);
            if app.queue_pos == 1 {
                break;
            }
            assert!(!app.ended, "gapless handover must not end playback");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(app.queue_pos, 1, "advanced gaplessly to the second track");
        assert_eq!(app.info.as_ref().map(|i| i.path.clone()), Some(second));
        assert!(app.playing, "still playing after the handover");
        assert!(app.gapless_pending.is_none());
        let pos = app.elapsed_secs();
        assert!(pos < 2.5, "successor position near its start, got {pos}");
        app.stop_playback();
    }
}