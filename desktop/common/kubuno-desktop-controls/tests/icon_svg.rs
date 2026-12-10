//! SVG icons are rendered by the framework itself (`kubuno_desktop_raster::svg`), so these run on
//! every system, without a window, a device or COM: an SVG drawn in `currentColor`, a 2:1 green
//! one, a multicolour one on the 16 px grid, and one held by a resource.

use kubuno_desktop_controls::icon_image::{image_size, rasterize, set_resource_loader, Raster};
use kubuno_desktop_gfx::Color;

fn fixture(name: &str) -> String {
    format!("{}/tests/fixtures/icons/{name}", env!("CARGO_MANIFEST_DIR"))
}

const INK: Color = Color { r: 0.0, g: 0.0, b: 1.0, a: 1.0 };

/// The pixel at (x, y) as (r, g, b, a), premultiplied.
fn px(r: &Raster, x: u32, y: u32) -> (u8, u8, u8, u8) {
    let i = ((y * r.width + x) * 4) as usize;
    (r.pixels[i + 2], r.pixels[i + 1], r.pixels[i], r.pixels[i + 3])
}

fn render(name: &str, size: u32) -> Raster {
    rasterize(&fixture(name), size, size, INK, None).unwrap_or_else(|| panic!("{name} could not be drawn"))
}

#[test]
fn an_svg_follows_the_colour_and_its_scaling() {
    // `currentColor` is the colour asked for: the square's outline is blue.
    let r = render("currentcolor.svg", 48);
    let edge = (0..48).map(|y| px(&r, 6, y)).find(|p| p.3 > 200).expect("an outline pixel on the left edge");
    assert!(edge.2 > 200 && edge.0 < 40, "{edge:?}");
    // A 2:1 SVG fits a square box (transparent bands above and below)…
    let fit = render("wide.svg", 32);
    assert_eq!(px(&fit, 16, 2).3, 0);
    assert!(px(&fit, 16, 16).1 > 200);
    // …and covers it with `scaling=Fill`.
    let fill = rasterize(&format!("{}scaling=Fill", fixture("wide.svg")), 32, 32, INK, None).expect("fill");
    assert!(px(&fill, 16, 2).1 > 200);
    assert_eq!(image_size(&fixture("wide.svg")), Some((48.0, 24.0)));
}

#[test]
fn a_multicolour_icon_keeps_its_colours_on_the_pixel_grid() {
    // The Paste icon: an amber board, a grey clip, a white sheet outlined in blue.
    for (size, k) in [(16, 1), (32, 2)] {
        let r = render("paste.svg", size);
        assert_eq!(px(&r, 3 * k, 8 * k), (0xff, 0xb9, 0x00, 0xff), "the board at {size} px");
        assert_eq!(px(&r, 6 * k, k), (0x60, 0x5e, 0x5c, 0xff), "the clip at {size} px");
        assert_eq!(px(&r, 10 * k, 13 * k), (0xff, 0xff, 0xff, 0xff), "the sheet at {size} px");
        assert_eq!(px(&r, 6 * k, 10 * k), (0x2b, 0x57, 0x9a, 0xff), "the sheet's outline at {size} px");
        assert_eq!(px(&r, 0, 0).3, 0);
        // Drawn on the grid: the straight edge of the board is not softened.
        assert_eq!(px(&r, 2 * k - 1, 8 * k).3, 0);
    }
}

#[test]
fn the_opacity_of_the_colour_fades_the_whole_icon() {
    // A disabled control paints its icon in a faded colour: a multicolour icon fades with it.
    let faded = rasterize(&fixture("paste.svg"), 16, 16, Color { a: 0.4, ..INK }, None).expect("faded");
    assert_eq!(px(&faded, 3, 8), (0x66, 0x4a, 0x00, 0x66));
    // A tint replaces every colour, and the colour's opacity with it.
    let tinted = rasterize(&format!("{}tint=#00ff00", fixture("paste.svg")), 16, 16, Color { a: 0.4, ..INK }, None).expect("tinted");
    assert_eq!(px(&tinted, 3, 8), (0, 0xff, 0, 0xff));
}

#[test]
fn an_svg_of_a_resource_is_drawn_and_a_missing_one_is_not() {
    set_resource_loader(|uri| (uri == "kbres:icons/dot").then(|| br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 2 2"><rect width="2" height="2" fill="#ff0000"/></svg>"##.to_vec()));
    let r = rasterize("kbres:icons/dot", 8, 8, INK, None).expect("the resource");
    assert_eq!(px(&r, 4, 4), (0xff, 0, 0, 0xff));
    assert!(rasterize("kbres:icons/nope", 8, 8, INK, None).is_none());
    assert!(rasterize(&fixture("nope.svg"), 8, 8, INK, None).is_none());
}
