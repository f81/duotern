//! A QR code another device's camera reads: its modules and the painter that
//! draws them.
//!
//! Connect from mobile ([`super::pair`]) shows a pairing link this way and the
//! Tailscale sign-in ([`super::tailnet`]) a sign-in link. The code is dark
//! modules the caller sets on a white card with a quiet zone in both themes
//! (phone cameras read no inverted codes). The painter draws each module a
//! whole number of device pixels, so the code stays crisp at any scale.

use std::sync::Arc;

use stencil_ui::{PaintCx, Painted, color::Rgba, gfx};

/// A QR code's modules.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Qr {
	/// Modules a side.
	size: usize,
	/// Dark modules, row by row.
	dark: Vec<bool>,
}

impl Qr {
	/// `text` as a QR code (medium error correction).
	///
	/// # Errors
	/// Says why `text` does not fit a QR code.
	pub fn encode(text: &str) -> Result<Self, String> {
		let code =
			qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).map_err(|e| {
				stencil_i18n::tr!(
					"files_carly.pair_sheet.the_code_does_not_fit_a_qr_code_error",
					error = format!("{e:?}")
				)
			})?;
		let side = code.size();
		let size = usize::try_from(side).map_err(|e| e.to_string())?;
		let dark = (0..side)
			.flat_map(|y| (0..side).map(move |x| (x, y)))
			.map(|(x, y)| code.get_module(x, y))
			.collect();
		Ok(Self { size, dark })
	}

	/// Modules a side (none for a code that could not be made).
	#[cfg(desktop)]
	pub const fn modules(&self) -> usize {
		self.size
	}

	/// Whether the module at column `x`, row `y` is dark.
	fn at(&self, x: usize, y: usize) -> bool {
		self.dark[y * self.size + x]
	}
}

/// The code drawn in its box.
pub struct QrPaint(pub Arc<Qr>);

impl Painted for QrPaint {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		paint(cx, &self.0);
	}
}

/// Paints `qr`'s dark modules centered in the content box, each module a
/// whole number of device pixels and every edge on one, so the code stays
/// crisp at any scale.
fn paint(cx: &mut PaintCx<'_>, qr: &Qr) {
	if qr.size == 0 {
		return;
	}
	let scale = cx.scale.max(1.0);
	let modules = f32::from(u16::try_from(qr.size).unwrap_or(u16::MAX));
	let side = cx.content.raw().w.min(cx.content.raw().h);
	let module = ((side * scale / modules).floor().max(1.0)) / scale;
	let total = module * modules;
	let snap = |v: f32| (v * scale).round() / scale;
	let x0 = snap(cx.content.raw().x + (cx.content.raw().w - total) / 2.0);
	let y0 = snap(cx.content.raw().y + (cx.content.raw().h - total) / 2.0);
	let ink = gfx::Paint::Solid(Rgba::new(0.035, 0.035, 0.04, 1.0));
	let at = |i: usize| f32::from(u16::try_from(i).unwrap_or(u16::MAX)) * module;
	for y in 0..qr.size {
		let mut x = 0;
		while x < qr.size {
			if !qr.at(x, y) {
				x += 1;
				continue;
			}
			let run = x;
			while x < qr.size && qr.at(x, y) {
				x += 1;
			}
			let rect = gfx::Rect { x: x0 + at(run), y: y0 + at(y), w: at(x - run), h: module };
			cx.scene.fill(rect, gfx::Radii::ZERO, &ink);
		}
	}
}
