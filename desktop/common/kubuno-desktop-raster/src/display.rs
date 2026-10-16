//! The frame's display list: what the canvas recorded, resolved to device space.
//!
//! The canvas (`canvas`) runs the widgets' paint code once per frame and turns every call into
//! [`Op`]s whose geometry, colours, glyph masks and images are final - no text shaping, no font
//! lookup, no path building is left. Each op knows its ink bounds (every pixel it can touch,
//! anti-aliasing included, already cut by its clips) and a content hash.
//!
//! The renderer (`render`) then replays the ops that touch a region into that region, and the tile
//! tracker (`tiles`) hashes, per tile, the ops that touch it: a tile whose hash did not change since
//! the last frame keeps its pixels.

use std::sync::Arc;

use kubuno_desktop_gfx::Image;

use crate::geom::Geometry;
use crate::glyphs::GlyphMask;
use crate::gradient::Gradient;
use crate::sample::ImagePaint;
use crate::scan::IRect;
use crate::shadow::ShadowMap;

/// How the pixels of an op are coloured.
#[derive(Clone)]
pub enum Paint {
    /// Premultiplied RGBA.
    Solid([u8; 4]),
    Gradient(Arc<Gradient>),
    /// An image sampled through the draw's transform.
    Image(Arc<ImagePaint>),
    /// Removes what is there: `dst *= 1 - coverage`.
    Erase,
}

impl Paint {
    pub fn hash(&self) -> u64 {
        match self {
            Paint::Solid(c) => 0x1000_0000_0000 | u32::from_le_bytes(*c) as u64,
            Paint::Gradient(g) => g.hash,
            Paint::Image(i) => i.hash,
            Paint::Erase => 0x2000_0000_0000,
        }
    }
}

/// A glyph mask placed at device pixel (`x`, `y`) (its top-left corner).
pub struct PlacedGlyph {
    pub mask: Arc<GlyphMask>,
    pub x: i32,
    pub y: i32,
}

pub enum OpKind {
    /// `rect` replaced by `rgba` (premultiplied): the frame's clear, a layer's ground.
    Clear { rect: IRect, rgba: [u8; 4] },
    /// Whole pixels of `rect` painted with `paint` (source-over).
    Rect { rect: IRect, paint: Paint },
    /// A shape: `geom` anchored at `anchor` (fixed point), painted with `paint`.
    Fill { geom: Arc<Geometry>, anchor: (i64, i64), paint: Paint },
    /// Glyph masks in one premultiplied colour.
    Glyphs { glyphs: Box<[PlacedGlyph]>, rgba: [u8; 4] },
    /// A shadow map, its full map's top-left corner at (`x`, `y`), in one colour.
    Shadow { map: Arc<ShadowMap>, x: i32, y: i32, rgb: [u8; 3] },
    /// Premultiplied RGBA pixels, 1:1, top-left corner at (`x`, `y`), at `opacity`.
    Image { image: Image, x: i32, y: i32, opacity: u8 },
    /// What follows until the matching [`OpKind::PopLayer`] is composited at `opacity`, through the
    /// optional shape.
    PushLayer { opacity: u8, clip: Option<(Arc<Geometry>, (i64, i64))> },
    PopLayer,
}

pub struct Op {
    /// Every pixel the op can write (ink, not layout), clipped to its clips and the surface.
    pub bounds: IRect,
    /// The clip the op is drawn through: index + 1 into [`DisplayList::clips`], 0 for none.
    pub clip: u32,
    pub hash: u64,
    pub kind: OpKind,
}

/// The shape of a clip.
pub enum ClipShape {
    /// Whole device pixels.
    Rect(IRect),
    /// Coverage of a shape (rounded rects, paths, rectangles on fractional pixels).
    Shape(Arc<Geometry>, (i64, i64)),
}

pub struct ClipNode {
    /// The enclosing clip: index + 1, 0 for none.
    pub parent: u32,
    pub shape: ClipShape,
    /// When this clip and every one around it are whole-pixel rectangles: their intersection
    /// (drawing through it needs no mask).
    pub aligned: Option<IRect>,
    /// Shape and parents.
    pub hash: u64,
}

/// One frame's ops.
pub struct DisplayList {
    pub width: u32,
    pub height: u32,
    pub ops: Vec<Op>,
    pub clips: Vec<ClipNode>,
}

impl DisplayList {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height, ops: Vec::new(), clips: Vec::new() }
    }

    pub fn surface(&self) -> IRect {
        IRect::new(0, 0, self.width as i32, self.height as i32)
    }

    /// Memory held (for the diagnostics; the list lives one frame).
    pub fn bytes(&self) -> usize {
        let glyphs: usize = self
            .ops
            .iter()
            .map(|o| match &o.kind {
                OpKind::Glyphs { glyphs, .. } => glyphs.len() * std::mem::size_of::<PlacedGlyph>(),
                _ => 0,
            })
            .sum();
        self.ops.capacity() * std::mem::size_of::<Op>() + self.clips.capacity() * std::mem::size_of::<ClipNode>() + glyphs
    }
}
