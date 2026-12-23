//! The voice along the hinge ([`Hinge`]): a waveform split between the two
//! screens, its upper half standing on the upper one's foot and its lower
//! half hanging from the lower one's top.
//!
//! What is heard comes in at the middle and runs out to both sides, so the
//! last second of talking lies across the hinge. Both screens hear the same
//! levels and draw them on their own clocks.

use std::collections::VecDeque;

use stencil_ui::{PaintCx, Painted, css::Property, gfx};

/// A bar's width and the distance from one to the next (px).
const BAR: f32 = 3.0;
const PITCH: f32 = 6.0;
/// How tall a bar is with nothing heard (px).
const REST: f32 = 2.0;
/// How long what is heard takes from the middle to an edge (ms).
const REACH_MS: f64 = 900.0;
/// How far behind the microphone the middle draws (ms), so a level eases
/// into the next one instead of jumping to it.
const LAG_MS: f64 = 90.0;

/// Half of the waveform, painted in `currentColor`.
#[derive(Debug, Default)]
pub struct Hinge {
	/// The levels heard lately, oldest first, and when (document clock, ms).
	heard: VecDeque<(f64, f32)>,
	/// It hangs from the top of its box.
	hangs: bool,
	/// The microphone is open: it moves.
	open:  bool,
}

impl Hinge {
	/// The half hanging from the top of its box, else the one standing on
	/// its foot.
	pub fn new(hangs: bool) -> Self {
		Self { hangs, ..Self::default() }
	}

	/// The microphone opened, or closed.
	pub fn open(&mut self, open: bool) {
		if open && !self.open {
			self.heard.clear();
		}
		self.open = open;
	}

	/// The microphone hears `level` (0 to 1) at `now`.
	pub fn hear(&mut self, level: f32, now: f64) {
		let gone = now - REACH_MS - 2.0 * LAG_MS;
		while self.heard.len() > 1 && self.heard[1].0 < gone {
			self.heard.pop_front();
		}
		self.heard.push_back((now, level));
	}

	/// The level at time `at`, between those heard around it.
	fn at(&self, at: f64) -> f32 {
		let next = self.heard.partition_point(|&(time, _)| time <= at);
		let Some(&(from, level)) = next.checked_sub(1).and_then(|last| self.heard.get(last)) else {
			return 0.0;
		};
		let Some(&(to, then)) = self.heard.get(next) else {
			return level;
		};
		#[expect(clippy::cast_possible_truncation, reason = "a fraction")]
		let share = ((at - from) / (to - from)) as f32;
		(then - level).mul_add(share, level)
	}
}

impl Painted for Hinge {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let r = cx.content.raw();
		let half = r.w / 2.0;
		if !self.open || half <= 0.0 {
			return;
		}
		let color = cx.style.color(Property::Color);
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "a screen's width in bars"
		)]
		let bars = (half / PITCH + 0.5) as u16;
		for bar in 0..bars {
			let off = (f32::from(bar) + 0.5) * PITCH;
			let out = off / half;
			let then = f64::from(out).mul_add(-REACH_MS, cx.now - LAG_MS);
			// It dies down toward the edges.
			let swell = 1.0 - out * out;
			let tall = (self.at(then) * swell).mul_add(r.h - REST, REST);
			// Its round end at the hinge lies past the edge.
			let y = if self.hangs {
				r.y - BAR
			} else {
				r.bottom() - tall
			};
			let paint = gfx::Paint::Solid(color.fade(1.0 - 0.75 * out));
			for x in [half - off, half + off] {
				let bar = gfx::Rect::new(r.x + x - BAR / 2.0, y, BAR, tall + BAR);
				cx.scene.fill(bar, gfx::Radii::all(BAR / 2.0), &paint);
			}
		}
		cx.request_frame();
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_level_eases_into_the_next_and_the_last_one_holds() {
		let mut hinge = Hinge::new(false);
		assert_eq!(hinge.at(0.0), 0.0, "nothing heard yet");
		hinge.hear(0.2, 100.0);
		hinge.hear(0.6, 200.0);
		assert_eq!(hinge.at(50.0), 0.0, "before the microphone opened");
		assert!((hinge.at(150.0) - 0.4).abs() < 1e-6);
		assert_eq!(hinge.at(900.0), 0.6);
		// What ran out past the edges is let go, but for the level it left on.
		hinge.hear(0.0, 5000.0);
		assert_eq!(hinge.heard.len(), 2);
	}
}
