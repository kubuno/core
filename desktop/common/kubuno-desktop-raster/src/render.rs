//! Replays a display list into one rectangle of the surface (a tile, a band, the whole surface).
//!
//! Everything a region needs is computed from global coordinates (see `geom`, `scan`, `blend`):
//! the region only decides which pixels are written. Clip masks and layers are region-sized
//! scratch, never surface-sized, and they are pooled per thread.

use crate::blend::{self, Coverage, View};
use crate::display::{ClipShape, DisplayList, Op, OpKind, Paint};
use crate::scan::{IRect, MaskSink, Scanner, Sink};

/// Reusable per-thread scratch: the scan converter's cells, mask and layer buffers.
#[derive(Default)]
pub struct Scratch {
    pub scanner: Scanner,
    masks: Vec<Vec<u8>>,
    layers: Vec<Vec<u8>>,
    samples: Vec<[u8; 4]>,
    sampler: crate::sample::SampleScratch,
}

/// An open layer: its pixels (view order, region-sized), the part of the region it covers, and
/// the push op.
struct Layer {
    buf: Vec<u8>,
    rect: IRect,
    op: usize,
}

/// The clip masks of a region, built on first use.
struct Masks {
    rect: IRect,
    /// Per clip node used here: (node index, mask slot or none for whole-pixel rectangles).
    nodes: Vec<(u32, Option<usize>)>,
    buffers: Vec<Vec<u8>>,
    /// Per buffer, its rows' summaries.
    rows: Vec<Vec<blend::MaskRow>>,
}

impl Masks {
    fn take_buffer(pool: &mut Vec<Vec<u8>>, len: usize) -> Vec<u8> {
        let mut b = pool.pop().unwrap_or_default();
        b.clear();
        b.resize(len, 0);
        b
    }

    fn coverage(&self, slot: usize) -> Coverage<'_> {
        Coverage { data: &self.buffers[slot], stride: self.rect.width() as usize, origin: (self.rect.x0, self.rect.y0), rows: &self.rows[slot] }
    }

    /// The mask slot of clip node `node` (index into `list.clips`) in this region, built on first
    /// use; `None` for a whole-pixel rectangle chain.
    fn get(&mut self, list: &DisplayList, node: u32, scanner: &mut Scanner, pool: &mut Vec<Vec<u8>>) -> Option<usize> {
        if let Some((_, slot)) = self.nodes.iter().find(|(n, _)| *n == node) {
            return *slot;
        }
        let clip = &list.clips[node as usize];
        if clip.aligned.is_some() {
            self.nodes.push((node, None));
            return None;
        }
        crate::tiles::note_mask();
        let r = self.rect;
        let (w, h) = (r.width() as usize, r.height() as usize);
        let mut buf = Self::take_buffer(pool, w * h);
        let empty = blend::MaskRow { nz0: r.x0, nz1: r.x0, full0: r.x0, full1: r.x0 };
        let mut rows = vec![empty; h];
        match &clip.shape {
            ClipShape::Rect(c) => {
                let c = c.intersect(&r);
                for y in c.y0..c.y1 {
                    let o = (y - r.y0) as usize * w;
                    buf[o + (c.x0 - r.x0) as usize..o + (c.x1 - r.x0) as usize].fill(255);
                    rows[(y - r.y0) as usize] = blend::MaskRow { nz0: c.x0, nz1: c.x1, full0: c.x0, full1: c.x1 };
                }
            }
            ClipShape::Shape(g, anchor) => {
                let mut sink = RowsSink { inner: MaskSink { data: &mut buf, rect: r }, rows: &mut rows, run: vec![(0, 0); h] };
                scanner.fill(g, *anchor, r, &mut sink);
            }
        }
        if clip.parent != 0 {
            let parent = clip.parent - 1;
            // A summary row narrowed to another's: still zero outside, still full inside.
            let narrow = |m: &mut blend::MaskRow, nz0: i32, nz1: i32, f0: i32, f1: i32| {
                m.nz0 = m.nz0.max(nz0);
                m.nz1 = m.nz1.min(nz1).max(m.nz0);
                m.full0 = m.full0.max(f0);
                m.full1 = m.full1.min(f1).max(m.full0);
            };
            match list.clips[parent as usize].aligned {
                Some(a) => {
                    let keep = a.intersect(&r);
                    for y in r.y0..r.y1 {
                        let o = (y - r.y0) as usize * w;
                        let row = &mut buf[o..o + w];
                        let m = &mut rows[(y - r.y0) as usize];
                        if keep.is_empty() || y < keep.y0 || y >= keep.y1 {
                            row.fill(0);
                            *m = empty;
                        } else {
                            row[..(keep.x0 - r.x0) as usize].fill(0);
                            row[(keep.x1 - r.x0) as usize..].fill(0);
                            narrow(m, keep.x0, keep.x1, keep.x0, keep.x1);
                        }
                    }
                }
                None => {
                    if let Some(p) = self.get(list, parent, scanner, pool) {
                        for (m, &k) in buf.iter_mut().zip(self.buffers[p].iter()) {
                            *m = blend::mul255(*m as u32, k as u32) as u8;
                        }
                        for (m, pm) in rows.iter_mut().zip(self.rows[p].iter()) {
                            narrow(m, pm.nz0, pm.nz1, pm.full0, pm.full1);
                        }
                    }
                }
            }
        }
        self.buffers.push(buf);
        self.rows.push(rows);
        let slot = self.buffers.len() - 1;
        self.nodes.push((node, Some(slot)));
        Some(slot)
    }
}

/// Writes coverage spans into a mask and summarises each row (see [`blend::MaskRow`]): the spans of
/// a row arrive left to right, so the non-zero range and the longest run of full coverage come for
/// free.
struct RowsSink<'a, 'r> {
    inner: MaskSink<'a>,
    rows: &'r mut [blend::MaskRow],
    /// Per row, the run of full coverage being extended.
    run: Vec<(i32, i32)>,
}

impl Sink for RowsSink<'_, '_> {
    #[inline]
    fn span(&mut self, y: i32, x0: i32, x1: i32, alpha: u8) {
        self.inner.span(y, x0, x1, alpha);
        let i = (y - self.inner.rect.y0) as usize;
        let m = &mut self.rows[i];
        if m.nz1 <= m.nz0 {
            m.nz0 = x0;
        }
        m.nz1 = x1;
        if alpha == 255 {
            let run = &mut self.run[i];
            if run.1 == x0 && run.1 > run.0 {
                run.1 = x1;
            } else {
                *run = (x0, x1);
            }
            if run.1 - run.0 > m.full1 - m.full0 {
                m.full0 = run.0;
                m.full1 = run.1;
            }
        }
    }
}

/// The colour source of a paint, in the view's order.
enum Resolved<'a> {
    Solid([u8; 4]),
    Gradient(&'a crate::gradient::Gradient),
    Image(&'a crate::sample::ImagePaint),
    Erase,
}

fn resolve(paint: &Paint, bgra: bool) -> Resolved<'_> {
    match paint {
        Paint::Solid(c) => Resolved::Solid(blend::order(*c, bgra)),
        Paint::Gradient(g) => Resolved::Gradient(g),
        Paint::Image(i) => Resolved::Image(i),
        Paint::Erase => Resolved::Erase,
    }
}

/// Spans of coverage painted into a view.
struct PaintSink<'v, 'a, 'p> {
    view: &'v mut View<'a>,
    paint: Resolved<'p>,
    clip: Option<Coverage<'v>>,
    samples: &'v mut Vec<[u8; 4]>,
    sampler: &'v mut crate::sample::SampleScratch,
}

impl PaintSink<'_, '_, '_> {
    /// Pixels `x0..x1` of row `y` at coverage `alpha`, times `mask` when given.
    #[inline]
    fn paint(&mut self, y: i32, x0: i32, x1: i32, alpha: u8, mask: Option<&[u8]>) {
        let bgra = self.view.bgra;
        let row = self.view.row(y, x0, x1);
        match self.paint {
            Resolved::Solid(c) => match mask {
                None => blend::over_row(row, blend::scale4(c, alpha as u32)),
                Some(cov) => blend::over_row_masked(row, c, alpha, cov),
            },
            Resolved::Gradient(g) => {
                for (i, p) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let a = match mask {
                        None => alpha as u32,
                        Some(cov) => blend::mul255(alpha as u32, cov[i] as u32),
                    };
                    if a == 0 {
                        continue;
                    }
                    blend::over_px(p, blend::scale4(blend::order(g.at(x0 + i as i32, y), bgra), a));
                }
            }
            Resolved::Image(img) => {
                img.row(y, x0, x1, self.samples, self.sampler);
                let k = blend::mul255(alpha as u32, img.opacity as u32);
                for (i, (p, s)) in row.as_chunks_mut::<4>().0.iter_mut().zip(self.samples.iter()).enumerate() {
                    let a = match mask {
                        None => k,
                        Some(cov) => blend::mul255(k, cov[i] as u32),
                    };
                    if a == 0 || *s == [0; 4] {
                        continue;
                    }
                    blend::over_px(p, blend::scale4(blend::order(*s, bgra), a));
                }
            }
            Resolved::Erase => blend::erase_row(row, alpha, mask),
        }
    }
}

impl Sink for PaintSink<'_, '_, '_> {
    #[inline]
    fn span(&mut self, y: i32, x0: i32, x1: i32, alpha: u8) {
        let clip = self.clip;
        blend::clip_parts(clip, y, x0, x1, |a, b, mask| self.paint(y, a, b, alpha, mask));
    }
}

/// Draws one op (not a layer op) into `view`, over `eff`.
fn draw(op: &Op, view: &mut View<'_>, eff: IRect, clip: Option<Coverage<'_>>, scanner: &mut Scanner, samples: &mut Vec<[u8; 4]>, sampler: &mut crate::sample::SampleScratch) {
    let bgra = view.bgra;
    match &op.kind {
        OpKind::Clear { rgba, .. } => {
            let c = blend::order(*rgba, bgra);
            for y in eff.y0..eff.y1 {
                blend::fill_row(view.row(y, eff.x0, eff.x1), c);
            }
        }
        OpKind::Rect { paint, .. } => {
            let mut sink = PaintSink { view, paint: resolve(paint, bgra), clip, samples, sampler };
            for y in eff.y0..eff.y1 {
                sink.span(y, eff.x0, eff.x1, 255);
            }
        }
        OpKind::Fill { geom, anchor, paint } => {
            let mut sink = PaintSink { view, paint: resolve(paint, bgra), clip, samples, sampler };
            scanner.fill(geom, *anchor, eff, &mut sink);
        }
        OpKind::Glyphs { glyphs, rgba } => {
            let c = blend::order(*rgba, bgra);
            for g in glyphs.iter() {
                let m = &g.mask;
                let gr = IRect::new(g.x, g.y, g.x + m.width as i32, g.y + m.height as i32).intersect(&eff);
                if gr.is_empty() {
                    continue;
                }
                for y in gr.y0..gr.y1 {
                    let o = ((y - g.y) as usize) * m.width as usize;
                    blend::clip_parts(clip, y, gr.x0, gr.x1, |a, b, cl| {
                        let cov = &m.coverage[o + (a - g.x) as usize..o + (b - g.x) as usize];
                        blend::over_coverage_row(view.row(y, a, b), c, cov, cl);
                    });
                }
            }
        }
        OpKind::Shadow { map, x, y: my, rgb } => {
            let sr = IRect::new(*x, *my, x + map.width, my + map.height).intersect(&eff);
            if sr.is_empty() {
                return;
            }
            let c = blend::order([rgb[0], rgb[1], rgb[2], 255], bgra);
            let (mid_l, mid_r) = map.middle();
            let x = *x;
            for y in sr.y0..sr.y1 {
                let stored = map.stored_row(y - my);
                blend::clip_parts(clip, y, sr.x0, sr.x1, |px0, px1, cl| {
                    let (i0, i1) = (px0 - x, px1 - x);
                    // Left band, middle run (one value), right band.
                    let parts = [(i0, i1.min(mid_l)), (i0.max(mid_l), i1.min(mid_r)), (i0.max(mid_r), i1)];
                    for (k, (a, b)) in parts.into_iter().enumerate() {
                        if a >= b {
                            continue;
                        }
                        let cl = cl.map(|m| &m[(a - i0) as usize..(b - i0) as usize]);
                        let dst = view.row(y, x + a, x + b);
                        match k {
                            0 => blend::over_coverage_row(dst, c, &stored[a as usize..b as usize], cl),
                            1 => {
                                let v = stored[mid_l as usize];
                                match cl {
                                    None => blend::over_row(dst, blend::scale4(c, v as u32)),
                                    Some(cl) => blend::over_scaled_coverage_row(dst, c, cl, None, v),
                                }
                            }
                            _ => {
                                let s0 = (mid_l + 1 + (a - mid_r)) as usize;
                                blend::over_coverage_row(dst, c, &stored[s0..s0 + (b - a) as usize], cl);
                            }
                        }
                    }
                });
            }
        }
        OpKind::Image { image, x, y: iy, opacity } => {
            let (iw, ih) = (image.width() as i32, image.height() as i32);
            let ir = IRect::new(*x, *iy, x + iw, iy + ih).intersect(&eff);
            if ir.is_empty() {
                return;
            }
            let px = image.pixels();
            for y in ir.y0..ir.y1 {
                blend::clip_parts(clip, y, ir.x0, ir.x1, |a, b, cl| {
                    let o = (((y - iy) * iw + (a - x)) * 4) as usize;
                    let src = &px[o..o + (b - a) as usize * 4];
                    blend::over_image_row(view.row(y, a, b), src, *opacity, cl, bgra);
                });
            }
        }
        OpKind::PushLayer { .. } | OpKind::PopLayer => {}
    }
}
/// Replays `ops` (indices into `list.ops`, in order) into `region` of `view`. The region is first
/// cleared to transparent, so its pixels depend on the ops alone.
pub fn render_region(list: &DisplayList, ops: &[u32], region: IRect, view: &mut View<'_>, scratch: &mut Scratch) {
    // Clamp to the pixels the view actually backs. Every `view.row` below (the pre-clear and each
    // op's `eff`, which only ever shrinks from `region`) then stays inside `data`. Without this a
    // dirty rect reaching past the window would index past a page-exact SHM/wl_shm mapping and fault.
    let region = region.intersect(&view.bounds());
    if region.is_empty() {
        return;
    }
    // A clear covering the whole region first makes the pre-clear useless.
    let covered = ops.first().is_some_and(|&i| matches!(&list.ops[i as usize].kind, OpKind::Clear { rect, .. } if rect.contains(&region)));
    if !covered {
        for y in region.y0..region.y1 {
            view.row(y, region.x0, region.x1).fill(0);
        }
    }
    let Scratch { scanner, masks: mask_pool, layers: layer_pool, samples, sampler, .. } = scratch;
    let mut masks = Masks { rect: region, nodes: Vec::new(), buffers: Vec::new(), rows: Vec::new() };
    let mut layers: Vec<Layer> = Vec::new();
    let rw = region.width() as usize;
    let rh = region.height() as usize;
    for &i in ops {
        let op = &list.ops[i as usize];
        let mut eff = region.intersect(&op.bounds);
        let mut slot = None;
        if op.clip != 0 {
            let node = op.clip - 1;
            match list.clips[node as usize].aligned {
                Some(a) => eff = eff.intersect(&a),
                None => slot = masks.get(list, node, scanner, mask_pool),
            }
        }
        match &op.kind {
            OpKind::PushLayer { .. } => {
                let mut buf = layer_pool.pop().unwrap_or_default();
                buf.clear();
                buf.resize(rw * rh * 4, 0);
                let rect = match layers.last() {
                    Some(parent) => eff.intersect(&parent.rect),
                    None => eff,
                };
                layers.push(Layer { buf, rect, op: i as usize });
                continue;
            }
            OpKind::PopLayer => {
                let Some(layer) = layers.pop() else { continue };
                let push = &list.ops[layer.op];
                let OpKind::PushLayer { opacity, clip: shape } = &push.kind else { continue };
                let rect = layer.rect;
                if !rect.is_empty() {
                    // The layer's shape and the clips around it, as one coverage over the region.
                    let mut cov: Option<Vec<u8>> = shape.as_ref().map(|(g, anchor)| {
                        let mut m = Masks::take_buffer(mask_pool, rw * rh);
                        scanner.fill(g, *anchor, rect, &mut MaskSink { data: &mut m, rect: region });
                        m
                    });
                    let push_slot = if push.clip != 0 && list.clips[(push.clip - 1) as usize].aligned.is_none() {
                        masks.get(list, push.clip - 1, scanner, mask_pool)
                    } else {
                        None
                    };
                    if let Some(p) = push_slot {
                        let pm = &masks.buffers[p];
                        match cov.as_mut() {
                            Some(m) => {
                                for (a, &b) in m.iter_mut().zip(pm.iter()) {
                                    *a = blend::mul255(*a as u32, b as u32) as u8;
                                }
                            }
                            None => cov = Some(pm.clone()),
                        }
                    }
                    let coverage = cov.as_deref().map(|d| Coverage { data: d, stride: rw, origin: (region.x0, region.y0), rows: &[] });
                    match layers.last_mut() {
                        Some(parent) => {
                            let mut pv = View { data: &mut parent.buf, stride: rw * 4, origin: (region.x0, region.y0), bgra: view.bgra };
                            composite(&mut pv, &layer.buf, rw, region, rect, *opacity, coverage);
                        }
                        None => composite(view, &layer.buf, rw, region, rect, *opacity, coverage),
                    }
                    if let Some(c) = cov {
                        mask_pool.push(c);
                    }
                }
                layer_pool.push(layer.buf);
                continue;
            }
            _ => {}
        }
        if eff.is_empty() {
            continue;
        }
        let cov = slot.map(|s| masks.coverage(s));
        match layers.last_mut() {
            Some(layer) => {
                let eff = eff.intersect(&layer.rect);
                if eff.is_empty() {
                    continue;
                }
                let mut lv = View { data: &mut layer.buf, stride: rw * 4, origin: (region.x0, region.y0), bgra: view.bgra };
                draw(op, &mut lv, eff, cov, scanner, samples, sampler);
            }
            None => draw(op, view, eff, cov, scanner, samples, sampler),
        }
    }
    // Unbalanced layers (a push without its pop) are dropped, as the canvas drops them.
    for l in layers {
        layer_pool.push(l.buf);
    }
    mask_pool.extend(masks.buffers);
    // Bound the pools: a few buffers of the largest region seen.
    mask_pool.truncate(16);
    layer_pool.truncate(4);
}

/// Composites a layer's pixels (`src`, region-sized rows of `rw` pixels) over `rect` of `dst` at
/// `opacity` through `cov`.
fn composite(dst: &mut View<'_>, src: &[u8], rw: usize, region: IRect, rect: IRect, opacity: u8, cov: Option<Coverage<'_>>) {
    for y in rect.y0..rect.y1 {
        let i = (y - region.y0) as usize * rw * 4 + (rect.x0 - region.x0) as usize * 4;
        let s = &src[i..i + rect.width() as usize * 4];
        let c = cov.map(|k| k.row(y, rect.x0, rect.x1));
        blend::composite_row(dst.row(y, rect.x0, rect.x1), s, opacity, c);
    }
}
