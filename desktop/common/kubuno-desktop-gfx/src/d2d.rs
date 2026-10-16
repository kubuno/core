//! Conversions between the portable types and their Direct2D / DirectWrite counterparts (Windows only).
//! The Direct2D backend converts here, at its boundary, and nowhere else.

use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_JUSTIFIED,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
};

use crate::{Color, Rect, TextAlign};

impl From<Color> for D2D1_COLOR_F {
    fn from(c: Color) -> Self {
        D2D1_COLOR_F { r: c.r, g: c.g, b: c.b, a: c.a }
    }
}

impl From<&Color> for D2D1_COLOR_F {
    fn from(c: &Color) -> Self {
        (*c).into()
    }
}

impl From<D2D1_COLOR_F> for Color {
    fn from(c: D2D1_COLOR_F) -> Self {
        Color { r: c.r, g: c.g, b: c.b, a: c.a }
    }
}

impl From<Rect> for D2D_RECT_F {
    fn from(r: Rect) -> Self {
        D2D_RECT_F { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
    }
}

impl From<D2D_RECT_F> for Rect {
    fn from(r: D2D_RECT_F) -> Self {
        Rect::new(r.left, r.top, r.right, r.bottom)
    }
}

impl Rect {
    /// As Direct2D's rect (Windows only).
    pub fn d2d(&self) -> D2D_RECT_F {
        (*self).into()
    }
}

impl From<TextAlign> for DWRITE_TEXT_ALIGNMENT {
    fn from(a: TextAlign) -> Self {
        match a {
            TextAlign::Leading => DWRITE_TEXT_ALIGNMENT_LEADING,
            TextAlign::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
            TextAlign::Trailing => DWRITE_TEXT_ALIGNMENT_TRAILING,
            TextAlign::Justified => DWRITE_TEXT_ALIGNMENT_JUSTIFIED,
        }
    }
}

impl From<crate::ParagraphAlign> for windows::Win32::Graphics::DirectWrite::DWRITE_PARAGRAPH_ALIGNMENT {
    fn from(a: crate::ParagraphAlign) -> Self {
        use windows::Win32::Graphics::DirectWrite::{
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_FAR, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
        };
        match a {
            crate::ParagraphAlign::Near => DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
            crate::ParagraphAlign::Center => DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            crate::ParagraphAlign::Far => DWRITE_PARAGRAPH_ALIGNMENT_FAR,
        }
    }
}

impl From<DWRITE_TEXT_ALIGNMENT> for TextAlign {
    fn from(a: DWRITE_TEXT_ALIGNMENT) -> Self {
        match a {
            DWRITE_TEXT_ALIGNMENT_CENTER => TextAlign::Center,
            DWRITE_TEXT_ALIGNMENT_TRAILING => TextAlign::Trailing,
            DWRITE_TEXT_ALIGNMENT_JUSTIFIED => TextAlign::Justified,
            _ => TextAlign::Leading,
        }
    }
}
