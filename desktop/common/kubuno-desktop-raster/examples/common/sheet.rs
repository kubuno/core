//! The fixed widget sheet of the parity spike: every Files control of
//! `kubuno-drive-desktop-app-controls`, in each of its states, laid out at fixed DIP positions.
//! Painted through `&dyn Canvas` only, so the very same calls drive the portable raster canvas and
//! the Direct2D one.
//!
//! `hover` (a pointer position in DIP) turns the "rest" samples it touches into their hover state -
//! the live viewer passes the mouse; the PNG renders pass `None`.

use kubuno_drive_desktop_app_controls::breadcrumb_bar::breadcrumb_bar::{self, BreadcrumbSegment, BreadcrumbView};
use kubuno_drive_desktop_app_controls::button::{self, Button, IconButton, Size, State, Variant};
use kubuno_drive_desktop_app_controls::omnibar::omnibar::{self, OmnibarView};
use kubuno_drive_desktop_app_controls::scrollbar::{self, Scrollbar};
use kubuno_drive_desktop_app_controls::sidebar::{self, RowIcon, SidebarRowView, SidebarView};
use kubuno_drive_desktop_app_controls::storage::ring_shape::RingArc;
use kubuno_drive_desktop_app_controls::storage::storage_ring::storage_ring_properties::StorageRing;
use kubuno_drive_desktop_app_controls::storage::{storage_bar, StorageSeverity};
use kubuno_drive_desktop_app_controls::themes::shape::{self, radius};
use kubuno_drive_desktop_app_controls::toolbar::{self, ButtonVisual, ToolbarButton, ToolbarView};
use kubuno_drive_desktop_app_controls::{edit_box, switch, Canvas, Color, EditView, Images, Rect};

/// The sheet's size in DIP: 2560 x 1600 device pixels at scale 2.0.
pub const WIDTH: f32 = 1280.0;
pub const HEIGHT: f32 = 800.0;

/// A named region of the sheet (one widget sample), for the per-widget bounding-box comparison.
#[derive(Clone, Debug)]
#[allow(dead_code)] // read by canvas-parity, not by the viewer
pub struct Region {
    pub name: String,
    pub rect: Rect,
}

fn hovered(hover: Option<(f32, f32)>, r: &Rect) -> bool {
    hover.is_some_and(|(x, y)| r.contains(x, y))
}

/// Paints the whole sheet and returns the widget regions. The caller clears the surface to
/// `theme.window_background` first.
#[allow(clippy::type_complexity)] // the sample tables are read once, in place
pub fn paint(c: &dyn Canvas, hover: Option<(f32, f32)>) -> Vec<Region> {
    let t = c.theme().clone();
    let f = c.formats().clone();
    let mut regions = Vec::new();
    let mut region = |name: &str, rect: Rect| regions.push(Region { name: name.to_string(), rect });

    // Two panels, like the module area the controls live on.
    let left = Rect::new(16.0, 16.0, 628.0, 784.0);
    let right = Rect::new(644.0, 16.0, 1264.0, 784.0);
    for p in [&left, &right] {
        c.fill_rounded(p, radius::XL, &t.layer_background);
        c.stroke_rounded(p, radius::XL, &t.card_stroke);
    }
    c.push_bg(t.layer_background);

    // ── Buttons: every variant in every state ──────────────────────────────
    let x0 = 32.0;
    let mut y = 28.0;
    c.text("Buttons - variant x state", &Rect::new(x0, y, 600.0, y + 24.0), &f.heading, &t.text_primary, false);
    y += 30.0;
    let states = [State::Rest, State::Hover, State::Active, State::Disabled];
    for (i, name) in ["Rest", "Hover", "Active", "Disabled"].iter().enumerate() {
        let col = Rect::new(x0 + 96.0 + i as f32 * 124.0, y, x0 + 216.0 + i as f32 * 124.0, y + 16.0);
        c.text(name, &col, &f.caption, &t.text_tertiary, true);
    }
    y += 20.0;
    let variants = [
        (Variant::Primary, "Primary"),
        (Variant::Secondary, "Secondary"),
        (Variant::Ghost, "Ghost"),
        (Variant::Text, "Text"),
        (Variant::Danger, "Danger"),
        (Variant::TextDanger, "TextDanger"),
    ];
    for (variant, vname) in variants {
        c.text(vname, &Rect::new(x0, y, x0 + 92.0, y + 36.0), &f.body_small, &t.text_secondary, false);
        for (i, state) in states.iter().enumerate() {
            let b = Button::new("Envoyer").variant(variant);
            let r = Rect::new(x0 + 96.0 + i as f32 * 124.0, y, x0 + 216.0 + i as f32 * 124.0, y + 36.0);
            let state = if *state == State::Rest && hovered(hover, &r) { State::Hover } else { *state };
            button::draw(c, &r, &b, state);
            region(&format!("button-{vname}-{i}"), r);
        }
        y += 42.0;
    }

    // Sizes, icons, intrinsic widths (measured text: the layout depends on the font).
    let mut x = x0;
    for (size, label) in [(Size::Sm, "Petit"), (Size::Md, "Moyen"), (Size::Lg, "Grand")] {
        let b = Button::new(label).size(size).icon("Upload").variant(Variant::Secondary);
        let r = button::rect_at(c, &b, x, y);
        let state = if hovered(hover, &r) { State::Hover } else { State::Rest };
        button::draw(c, &r, &b, state);
        region(&format!("button-size-{label}"), r);
        x = r.right + 12.0;
    }
    let icon_only = Button::new("").icon("Settings").variant(Variant::Ghost);
    let r = Rect::new(x, y, x + 36.0, y + 36.0);
    button::draw(c, &r, &icon_only, if hovered(hover, &r) { State::Hover } else { State::Rest });
    region("button-icon-only", r);
    y += 52.0;

    // Round icon buttons (header 36/18, tinted 40/16).
    let mut x = x0;
    for (i, state) in states.iter().enumerate() {
        let r = Rect::new(x, y, x + 36.0, y + 36.0);
        let st = if *state == State::Rest && hovered(hover, &r) { State::Hover } else { *state };
        button::draw_icon_button(c, &r, &IconButton::header("Search"), st);
        region(&format!("iconbutton-header-{i}"), r);
        x += 44.0;
    }
    for (i, state) in states.iter().enumerate() {
        let r = Rect::new(x, y - 2.0, x + 40.0, y + 38.0);
        let st = if *state == State::Rest && hovered(hover, &r) { State::Hover } else { *state };
        button::draw_icon_button(c, &r, &IconButton::tinted("Pencil", 40.0, 16.0), st);
        region(&format!("iconbutton-tinted-{i}"), r);
        x += 48.0;
    }
    // Switches: on/off x enabled/disabled.
    x += 12.0;
    for (i, (on, enabled)) in [(true, true), (false, true), (true, false), (false, false)].into_iter().enumerate() {
        let r = switch::draw(c, (x, y + 8.0), on, enabled);
        region(&format!("switch-{i}"), r);
        x += 48.0;
    }
    y += 52.0;

    // ── Text roles ─────────────────────────────────────────────────────────
    c.text("Text roles", &Rect::new(x0, y, 600.0, y + 24.0), &f.heading, &t.text_primary, false);
    y += 28.0;
    let roles = [
        ("micro", &f.micro),
        ("caption", &f.caption),
        ("caption_strong", &f.caption_strong),
        ("body_small", &f.body_small),
        ("body", &f.body),
        ("body_strong", &f.body_strong),
        ("heading", &f.heading),
        ("heading_strong", &f.heading_strong),
        ("title", &f.title),
        ("role_display", &f.role_display),
    ];
    for (name, format) in roles {
        let h = (format.size * 1.45).ceil();
        c.text(name, &Rect::new(x0, y, x0 + 110.0, y + h), &f.caption, &t.text_tertiary, false);
        let r = Rect::new(x0 + 116.0, y, 612.0, y + h);
        c.text("Kubuno Documents - Ag 0123 éàç €", &r, format, &t.text_primary, false);
        region(&format!("text-{name}"), r);
        y += h + 2.0;
    }
    // Alignment, ellipsis, measured width marker.
    let r = Rect::new(x0, y, x0 + 180.0, y + 22.0);
    c.stroke_rounded(&r, 0.0, &t.divider);
    c.text_ellipsis("Un nom de fichier beaucoup trop long pour sa case.docx", &r, &f.body, &t.text_primary);
    region("text-ellipsis", r);
    let r = Rect::new(x0 + 192.0, y, x0 + 372.0, y + 22.0);
    c.stroke_rounded(&r, 0.0, &t.divider);
    c.text_ellipsis_center("Centré avec points de suspension, très long", &r, &f.body, &t.text_secondary);
    region("text-ellipsis-center", r);
    let r = Rect::new(x0 + 384.0, y, 612.0, y + 22.0);
    c.stroke_rounded(&r, 0.0, &t.divider);
    c.text_aligned("Aligné à droite", &r, &f.body, &t.accent, kubuno_drive_desktop_app_controls::TextAlign::Trailing);
    region("text-trailing", r);
    y += 28.0;
    let sample = "Mesure: Kubuno";
    let w = c.measure(sample, &f.body);
    let r = Rect::new(x0, y, x0 + w, y + 20.0);
    c.fill_rounded(&r, 0.0, &t.accent_light);
    c.text(sample, &r, &f.body, &t.text_nav_active, false);
    region("text-measured", r);

    // ── Right panel ────────────────────────────────────────────────────────
    let x1 = 660.0;
    let mut y = 28.0;
    c.text("Toolbar, breadcrumb, omnibar", &Rect::new(x1, y, 1250.0, y + 24.0), &f.heading, &t.text_primary, false);
    y += 30.0;

    // Toolbar: one of each button visual.
    let bar = Rect::new(x1, y, 1248.0, y + 40.0);
    let mut buttons = Vec::new();
    let mut bx = x1 + 4.0;
    let mut push = |w: f32, visual: ButtonVisual| {
        let r = Rect::new(bx, y + 4.0, bx + w, y + 36.0);
        bx += w + toolbar::ITEM_SPACING;
        (r, visual)
    };
    let specs = vec![
        push(116.0, ButtonVisual::NewButton { label: "Nouveau".into(), hot: false }),
        push(8.0, ButtonVisual::Separator),
        push(36.0, ButtonVisual::Icon { name: "Copy", hot: false, enabled: true }),
        push(36.0, ButtonVisual::Icon { name: "Trash2", hot: true, enabled: true }),
        push(36.0, ButtonVisual::Icon { name: "Share2", hot: false, enabled: false }),
        push(112.0, ButtonVisual::IconLabel { name: "Download", label: "Télécharger".into(), hot: false, enabled: true }),
        push(36.0, ButtonVisual::IconAccent { name: "Filter", hot: false }),
        push(56.0, ButtonVisual::IconChevron { name: "LayoutGrid", accent_layer: false, hot: false }),
        push(36.0, ButtonVisual::Toggle { name: "Info", on: true, hot: false }),
        push(36.0, ButtonVisual::Toggle { name: "List", on: false, hot: false }),
    ];
    for (r, visual) in specs {
        let hot = hovered(hover, &r);
        let visual = match visual {
            ButtonVisual::NewButton { label, hot: h } => ButtonVisual::NewButton { label, hot: h || hot },
            ButtonVisual::Icon { name, hot: h, enabled } => ButtonVisual::Icon { name, hot: h || hot, enabled },
            ButtonVisual::IconLabel { name, label, hot: h, enabled } => ButtonVisual::IconLabel { name, label, hot: h || hot, enabled },
            ButtonVisual::IconAccent { name, hot: h } => ButtonVisual::IconAccent { name, hot: h || hot },
            ButtonVisual::IconChevron { name, accent_layer, hot: h } => ButtonVisual::IconChevron { name, accent_layer, hot: h || hot },
            ButtonVisual::Toggle { name, on, hot: h } => ButtonVisual::Toggle { name, on, hot: h || hot },
            other => other,
        };
        buttons.push(ToolbarButton { rect: r, visual });
    }
    toolbar::draw(c, &ToolbarView { card: Some(bar), buttons });
    region("toolbar", bar);
    y += 50.0;

    // Breadcrumb: plain, then folded behind the ellipsis.
    for (k, labels) in [vec!["Mon Drive", "Projets", "Kubuno", "Bureau"], vec!["…", "Spécifications", "Rendu portable"]].into_iter().enumerate() {
        let home = Rect::new(x1, y, x1 + 28.0, y + 32.0);
        c.vector_icon("Home", &home, 16.0, &t.text_secondary);
        let home_chevron = Rect::new(x1 + 28.0, y, x1 + 40.0, y + 32.0);
        let mut sx = x1 + 46.0;
        let ellipsis = if k == 1 {
            let e = Rect::new(sx, y + 2.0, sx + 24.0, y + 30.0);
            sx += 24.0 + 22.0;
            Some((e, hovered(hover, &e)))
        } else {
            None
        };
        let mut segments = Vec::new();
        for label in labels.iter().filter(|l| **l != "…") {
            let w = c.measure(label, &f.body) + 16.0;
            let r = Rect::new(sx, y + 2.0, sx + w, y + 30.0);
            segments.push(BreadcrumbSegment { rect: r, label: label.to_string(), hot: hovered(hover, &r) || (k == 0 && *label == "Projets") });
            sx += w + 22.0;
        }
        breadcrumb_bar::draw(c, &BreadcrumbView { home_chevron, ellipsis, segments });
        region(&format!("breadcrumb-{k}"), Rect::new(x1, y, sx, y + 32.0));
        y += 36.0;
    }

    // Omnibar: at rest with its mode buttons, then focused with an edited path.
    let ob = Rect::new(x1, y, 1248.0, y + omnibar::HEIGHT);
    let modes = omnibar::mode_button_rects(&ob, 2);
    let mode_buttons = vec![(modes[0], "Search", hovered(hover, &modes[0])), (modes[1], "Filter", hovered(hover, &modes[1]))];
    let separator = Some(Rect::new(modes[0].right + 4.0, ob.top + 9.0, modes[0].right + 5.0, ob.bottom - 9.0));
    omnibar::draw(c, &OmnibarView { address_bar: ob, focused: false, active_mode_icon: Some("Folder"), clear_button: None, mode_buttons, separator });
    let text_rect = Rect::new(ob.left + 32.0, ob.top, modes[0].left - 8.0, ob.bottom);
    edit_box::draw_text(c, &text_rect, &EditView { text: "Mon Drive / Projets / Kubuno", caret: 0, anchor: 0 });
    region("omnibar-rest", ob);
    y += 44.0;
    let ob = Rect::new(x1, y, 1248.0, y + omnibar::HEIGHT);
    let clear = Rect::new(ob.right - 36.0, ob.top, ob.right - 8.0, ob.bottom);
    omnibar::draw(c, &OmnibarView { address_bar: ob, focused: true, active_mode_icon: Some("Search"), clear_button: Some(clear), mode_buttons: vec![], separator: None });
    let text = "rapport annuel 2026";
    let text_rect = Rect::new(ob.left + 32.0, ob.top, clear.left - 4.0, ob.bottom);
    edit_box::draw_text(c, &text_rect, &EditView { text, caret: text.len(), anchor: 8 });
    region("omnibar-focused", ob);
    y += 44.0;

    // Inline rename box.
    let er = Rect::new(x1, y, x1 + 260.0, y + 36.0);
    let text = "Budget prévisionnel.xlsx";
    edit_box::draw_box(c, &er, &EditView { text, caret: 19, anchor: 0 });
    region("editbox", er);

    // Storage bars (three severities) next to it.
    let mut sx = x1 + 280.0;
    for (pct, name) in [(42.0f64, "safe"), (81.0, "caution"), (95.0, "critical")] {
        let track = Rect::new(sx, y + 14.0, sx + 92.0, y + 20.0);
        c.fill_rounded(&track, 3.0, &t.drive_bar_track);
        let fill_w = storage_bar::value_bar_width(92.0, pct) as f32;
        let colour = severity_colour(&t, storage_bar::severity_default(pct));
        c.fill_rounded(&Rect::new(sx, y + 14.0, sx + fill_w, y + 20.0), 3.0, &colour);
        c.text(&format!("{pct:.0} %"), &Rect::new(sx, y + 22.0, sx + 92.0, y + 36.0), &f.micro, &t.text_secondary, true);
        region(&format!("storagebar-{name}"), Rect::new(sx, y + 12.0, sx + 92.0, y + 36.0));
        sx += 104.0;
    }
    y += 50.0;

    // ── Sidebar (expanded, compact, minimal overlay) + scrollbars ──────────
    c.text("Sidebar, scrollbars, storage", &Rect::new(x1, y, 1250.0, y + 24.0), &f.heading, &t.text_primary, false);
    y += 30.0;
    let images = Images::embedded();
    let side = Rect::new(x1, y, x1 + 232.0, y + 200.0);
    c.fill_rounded(&side, radius::XL, &t.window_background);
    let mut rows = Vec::new();
    let mut ry = side.top + 6.0;
    let entries: Vec<(&str, bool, bool, RowIcon, Option<bool>, f32)> = vec![
        ("Accueil", false, false, RowIcon::Bitmap(&images.home), None, 12.0),
        ("Mon Drive", false, true, RowIcon::Vector { name: "HardDrive", color: t.text_nav_active }, Some(true), 12.0),
        ("Projets", false, false, RowIcon::Bitmap(&images.folder), Some(false), 28.0),
        ("Favoris", false, false, RowIcon::Bitmap(&images.star), None, 12.0),
        ("Raccourcis", true, false, RowIcon::Glyph { text: "\u{E70D}", color: t.text_tertiary }, Some(true), 12.0),
        ("Nuage", false, false, RowIcon::Bitmap(&images.cloud), None, 12.0),
        ("Étiquettes", false, false, RowIcon::Bitmap(&images.tags), None, 12.0),
    ];
    for (label, section, selected, icon, chevron, indent) in entries {
        let h = if section { 28.0 } else { sidebar::SIDEBAR_ROW_HEIGHT };
        let r = Rect::new(side.left + 6.0, ry, side.right - 14.0, ry + h);
        let hot = hovered(hover, &r) || label == "Favoris";
        rows.push(SidebarRowView { rect: r, indent, label: label.to_string(), is_section: section, selected, hot, chevron, icon });
        ry += h + 2.0;
    }
    sidebar::draw(c, &SidebarView { clip: side, overlay: None, compact: false, dx: 0.0, rows });
    // Its vertical scrollbar: expanded with a hot thumb.
    if let Some(bar) = Scrollbar::new(&side, 600.0, 120.0, false, true) {
        scrollbar::draw(c, &bar, 1.0, true);
    }
    region("sidebar-expanded", side);

    // Compact rail.
    let rail = Rect::new(side.right + 12.0, y, side.right + 68.0, y + 200.0);
    c.fill_rounded(&rail, radius::XL, &t.window_background);
    let mut rows = Vec::new();
    let mut ry = rail.top + 6.0;
    for (i, name) in ["Home", "HardDrive", "Star", "Cloud", "Tag"].into_iter().enumerate() {
        let r = Rect::new(rail.left + 8.0, ry, rail.right - 8.0, ry + 36.0);
        let colour = if i == 1 { t.accent } else { t.text_secondary };
        rows.push(SidebarRowView { rect: r, indent: 0.0, label: String::new(), is_section: false, selected: i == 1, hot: hovered(hover, &r), chevron: None, icon: RowIcon::Vector { name, color: colour } });
        ry += 40.0;
    }
    sidebar::draw(c, &SidebarView { clip: rail, overlay: None, compact: true, dx: 0.0, rows });
    // Resting indicator scrollbar.
    if let Some(bar) = Scrollbar::new(&rail, 400.0, 0.0, false, false) {
        scrollbar::draw(c, &bar, 1.0, false);
    }
    region("sidebar-compact", rail);

    // Minimal-mode floating card (shadow, frosted fill, stroke) with one row.
    let overlay = Rect::new(rail.right + 20.0, y + 8.0, rail.right + 236.0, y + 84.0);
    let rows = vec![SidebarRowView {
        rect: Rect::new(overlay.left + 8.0, overlay.top + 8.0, overlay.right - 8.0, overlay.top + 44.0),
        indent: 12.0,
        label: "Partagés avec moi".into(),
        is_section: false,
        selected: true,
        hot: false,
        chevron: None,
        icon: RowIcon::Vector { name: "Users", color: t.text_nav_active },
    }];
    sidebar::draw(c, &SidebarView { clip: overlay, overlay: Some(overlay), compact: false, dx: 0.0, rows });
    region("sidebar-overlay", overlay);

    // Horizontal scrollbar, expanded, under the overlay.
    let hs = Rect::new(overlay.left, overlay.bottom + 12.0, overlay.right, overlay.bottom + 36.0);
    c.fill_rounded(&hs, 0.0, &t.card_background);
    if let Some(bar) = Scrollbar::new(&hs, 900.0, 300.0, true, true) {
        scrollbar::draw(c, &bar, 1.0, false);
    }
    region("scrollbar-horizontal", hs);

    // Storage rings (three severities + disabled).
    let mut rx = overlay.left;
    let ry0 = hs.bottom + 12.0;
    for (value, enabled) in [(35.0, true), (80.0, true), (96.0, true), (50.0, false)] {
        let ring = StorageRing { value, value_ring_thickness: 4.0, track_ring_thickness: 2.0, width: 44.0, height: 44.0, is_enabled: enabled, ..Default::default() };
        let l = ring.compute();
        let colour = match l.severity {
            Some(s) => severity_colour(&t, s),
            None => t.text_tertiary,
        };
        let origin = (rx, ry0);
        draw_ring(c, origin, &l.track_ring, &t.drive_bar_track);
        draw_ring(c, origin, &l.value_ring, &colour);
        region(&format!("storagering-{value}"), Rect::new(rx, ry0, rx + 44.0, ry0 + 44.0));
        rx += 54.0;
    }

    // ── Surfaces: shadows, tooltip, clip, images, layered icons ───────────
    let mut y = side.bottom + 16.0;
    c.text("Shadows, tooltip, clips, images, icons", &Rect::new(x1, y, 1250.0, y + 24.0), &f.heading, &t.text_primary, false);
    y += 32.0;
    let shadows: [(&str, &[shape::ShadowLayer], (f32, f32, f32)); 3] = [
        ("float", &shape::SHADOW_FLOAT, shape::SHADOW_GREY),
        ("window", &shape::SHADOW_WINDOW, shape::SHADOW_GREY),
        ("waffle", &shape::SHADOW_WAFFLE, shape::SHADOW_BLACK),
    ];
    let mut sx = x1 + 8.0;
    for (name, layers, colour) in shadows {
        let card = Rect::new(sx, y, sx + 120.0, y + 56.0);
        c.draw_shadow(&card, radius::FLOAT, layers, colour);
        c.fill_rounded(&card, radius::FLOAT, &t.card_background);
        c.text(name, &card, &f.body_strong, &t.text_primary, true);
        region(&format!("shadow-{name}"), card.inflate(24.0, 24.0));
        sx += 148.0;
    }
    // Tooltip bubble with its arrow.
    let tip = Rect::new(sx, y + 12.0, sx + 132.0, y + 40.0);
    c.draw_card_shadow(&tip, radius::SM);
    c.fill_rounded(&tip, radius::SM, &t.tooltip_background);
    let mid = (tip.left + tip.right) / 2.0;
    c.fill_triangle((mid - 6.0, tip.bottom), (mid + 6.0, tip.bottom), (mid, tip.bottom + 6.0), &t.tooltip_background);
    c.text("Info-bulle", &tip, &f.caption, &t.tooltip_foreground, true);
    region("tooltip", Rect::new(tip.left, tip.top, tip.right, tip.bottom + 6.0));
    y += 80.0;

    // Rounded clip (avatar), spinner arcs, images at native sizes, layered and brand icons.
    let mut sx = x1 + 8.0;
    let avatar = Rect::new(sx, y, sx + 48.0, y + 48.0);
    c.push_clip_rounded(&avatar, 24.0);
    c.fill_rounded(&avatar, 0.0, &t.accent_light);
    c.image(&images.folder, &avatar, 64.0);
    c.pop_clip_rounded();
    region("clip-rounded", avatar);
    sx += 64.0;
    for (i, sweep) in [1.2f32, 3.6, 5.6].into_iter().enumerate() {
        let centre = (sx + 20.0, y + 24.0);
        c.stroke_arc(centre, 16.0, 0.0, std::f32::consts::TAU, 3.0, &t.surface_3);
        c.stroke_arc(centre, 16.0, -std::f32::consts::FRAC_PI_2, sweep, 3.0, &t.accent);
        region(&format!("spinner-{i}"), Rect::new(sx, y + 4.0, sx + 40.0, y + 44.0));
        sx += 48.0;
    }
    for (i, (img, size)) in [(&images.home, 16.0f32), (&images.star, 24.0), (&images.cloud, 32.0), (&images.tags, 16.0)].into_iter().enumerate() {
        let r = Rect::new(sx, y + 8.0, sx + 32.0, y + 40.0);
        c.image_alpha(img, &r, size, if i == 3 { 0.5 } else { 1.0 });
        region(&format!("image-{i}"), r);
        sx += 40.0;
    }
    for (name, layered) in [("Folder", false), ("Settings", false), ("Filter", true), ("DriveLogo", false), ("MailLogo", false), ("Inbox", false), ("Star", false)] {
        let r = Rect::new(sx, y + 4.0, sx + 40.0, y + 44.0);
        if layered {
            c.vector_icon_layered(name, &r, 24.0, &t.text_secondary, &t.accent);
        } else {
            c.vector_icon(name, &r, 24.0, &t.text_secondary);
        }
        region(&format!("icon-{name}"), r);
        sx += 44.0;
    }
    y += 56.0;

    // Top-rounded tab shape, erase (transparent hole), axis-aligned clip of a long label.
    let tab = Rect::new(x1 + 8.0, y, x1 + 168.0, y + 36.0);
    c.fill_top_rounded(&tab, 8.0, &t.tab_active_background);
    c.stroke_rounded(&Rect::new(tab.left, tab.bottom - 1.0, tab.right + 200.0, tab.bottom), 0.0, &t.divider);
    c.text_ellipsis("Onglet actif - Kubuno Documents", &Rect::new(tab.left + 12.0, tab.top, tab.right - 12.0, tab.bottom), &f.caption_strong, &t.text_primary);
    region("tab", tab);
    let clip = Rect::new(x1 + 190.0, y + 6.0, x1 + 330.0, y + 30.0);
    c.push_clip(&clip);
    c.fill_rounded(&clip.inflate(10.0, 10.0), 0.0, &t.warning_light);
    c.text("Texte coupé par un clip axis-aligned", &Rect::new(clip.left + 4.0, clip.top, clip.left + 400.0, clip.bottom), &f.body, &t.caution, false);
    c.pop_clip();
    region("clip-axis", clip);
    let hole = Rect::new(x1 + 350.0, y + 2.0, x1 + 430.0, y + 34.0);
    c.fill_rounded(&hole.inflate(6.0, 6.0), radius::SM, &t.danger_light);
    c.erase_rounded(&hole, radius::LG);
    region("erase", hole.inflate(6.0, 6.0));

    c.pop_bg();
    let _ = Color::TRANSPARENT;
    regions
}

fn severity_colour(t: &kubuno_drive_desktop_app_controls::Theme, s: StorageSeverity) -> Color {
    match s {
        StorageSeverity::Safe => t.accent,
        StorageSeverity::Caution => t.warning,
        StorageSeverity::Critical => t.danger,
    }
}

/// A `RingShape` result drawn with the canvas' arc primitive (angles: 0 at the top, clockwise, in
/// degrees, as in Files; the canvas wants radians from the right).
fn draw_ring(c: &dyn Canvas, origin: (f32, f32), ring: &kubuno_drive_desktop_app_controls::storage::ring_shape::ring_shape_properties::RingShape, colour: &Color) {
    if ring.stroke_thickness <= 0.0 {
        return;
    }
    let Some(arc) = ring.compute() else { return };
    let width = ring.stroke_thickness as f32;
    match arc {
        RingArc::Ellipse { center, radius_x, .. } => {
            let centre = (origin.0 + center.x as f32, origin.1 + center.y as f32);
            c.stroke_arc(centre, radius_x as f32, 0.0, std::f32::consts::TAU, width, colour);
        }
        RingArc::Arc { radius_width, .. } => {
            let centre = (origin.0 + ring.width as f32 / 2.0, origin.1 + ring.height as f32 / 2.0);
            let start = (ring.start_angle as f32 - 90.0).to_radians();
            let sweep = (ring.end_angle - ring.start_angle) as f32;
            c.stroke_arc(centre, radius_width as f32, start, sweep.to_radians(), width, colour);
        }
    }
}
