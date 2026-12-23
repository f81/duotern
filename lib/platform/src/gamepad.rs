//! Game controllers: a handheld's built-in buttons and sticks, or a
//! connected pad's, as [`Event::Gamepad`](crate::Event::Gamepad). Only the
//! Android host reads them.

use stencil_math::Vec2;

/// A controller button, by its name on an Xbox pad (what Android calls it,
/// wherever the maker printed the letter).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GamepadButton {
	/// The confirming face button.
	A,
	/// The canceling face button.
	B,
	/// The face button beside A.
	X,
	/// The face button beside B.
	Y,
	/// The left shoulder button.
	L1,
	/// The right shoulder button.
	R1,
	/// The left trigger, pressed past its middle where it is analog.
	L2,
	/// The right trigger, likewise.
	R2,
	/// The left stick, pushed in.
	L3,
	/// The right stick, pushed in.
	R3,
	/// The left menu button.
	Select,
	/// The right menu button.
	Start,
	/// Up on the directional pad.
	Up,
	/// Down on the directional pad.
	Down,
	/// Left on the directional pad.
	Left,
	/// Right on the directional pad.
	Right,
}

impl GamepadButton {
	/// Every button.
	pub const ALL: [Self; 16] = [
		Self::A,
		Self::B,
		Self::X,
		Self::Y,
		Self::L1,
		Self::R1,
		Self::L2,
		Self::R2,
		Self::L3,
		Self::R3,
		Self::Select,
		Self::Start,
		Self::Up,
		Self::Down,
		Self::Left,
		Self::Right,
	];

	/// Its name in lower case (`a`, `l2`, `start`, `up`).
	pub const fn name(self) -> &'static str {
		match self {
			Self::A => "a",
			Self::B => "b",
			Self::X => "x",
			Self::Y => "y",
			Self::L1 => "l1",
			Self::R1 => "r1",
			Self::L2 => "l2",
			Self::R2 => "r2",
			Self::L3 => "l3",
			Self::R3 => "r3",
			Self::Select => "select",
			Self::Start => "start",
			Self::Up => "up",
			Self::Down => "down",
			Self::Left => "left",
			Self::Right => "right",
		}
	}

	/// The button called `name` ([`Self::name`]).
	pub fn from_name(name: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|button| button.name() == name)
	}
}

/// One of a controller's two sticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GamepadStick {
	/// The left one.
	Left,
	/// The right one.
	Right,
}

/// What a controller did ([`Event::Gamepad`](crate::Event::Gamepad)).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GamepadEvent {
	/// A button went down or up. A button held when the window loses the
	/// controller goes up then.
	Button {
		/// Which one.
		button: GamepadButton,
		/// `true` for down, `false` for up.
		down:   bool,
		/// The system repeats a held button.
		repeat: bool,
	},
	/// A stick moved.
	Stick {
		/// Which one.
		stick: GamepadStick,
		/// Where it is, `-1..=1` on each axis with `y` down; zero anywhere in
		/// its dead zone.
		at:    Vec2,
	},
}

/// The share of a stick's throw around its center that counts as rest: worn
/// sticks drift there.
#[cfg(any(target_os = "android", test))]
const DEAD_ZONE: f32 = 0.15;
/// The least a stick moves to be reported again.
#[cfg(any(target_os = "android", test))]
const STICK_STEP: f32 = 0.02;
/// Where an analog trigger goes down, and where it comes up again: a finger
/// resting between them changes nothing.
#[cfg(any(target_os = "android", test))]
const TRIGGER: (f32, f32) = (0.5, 0.3);

/// A joystick motion's axes, as the system reports them.
#[cfg(any(target_os = "android", test))]
#[derive(Clone, Copy, Debug, Default)]
pub struct Axes {
	/// The left stick (`y` down).
	pub left:     Vec2,
	/// The right stick.
	pub right:    Vec2,
	/// The directional pad of controllers that report it as a hat.
	pub hat:      Vec2,
	/// The analog triggers, `0..=1`.
	pub triggers: [f32; 2],
}

/// What the controllers hold, from the two ways the system tells it: keys,
/// and joystick axes. A pad that reports a trigger or its directional pad
/// both ways presses it once.
#[cfg(any(target_os = "android", test))]
#[derive(Debug, Default)]
pub struct Pad {
	/// Buttons held by their keys, a bit each.
	keys:   u16,
	/// Buttons held by an axis.
	axes:   u16,
	/// Where the sticks were last reported.
	sticks: [Vec2; 2],
}

#[cfg(any(target_os = "android", test))]
impl Pad {
	/// `button`'s bit.
	const fn bit(button: GamepadButton) -> u16 {
		1 << button as u16
	}

	/// The key of `button` went down (again, when `repeat`) or up: the event
	/// that is, `None` when an axis already said so.
	pub fn key(&mut self, button: GamepadButton, down: bool, repeat: bool) -> Option<GamepadEvent> {
		let bit = Self::bit(button);
		let was = (self.keys | self.axes) & bit != 0;
		if down {
			self.keys |= bit;
		} else {
			self.keys &= !bit;
		}
		let held = (self.keys | self.axes) & bit != 0;
		(held != was || (held && repeat)).then_some(GamepadEvent::Button {
			button,
			down: held,
			repeat: held && was,
		})
	}

	/// The axes moved: `emit` hears what changed.
	pub fn motion(&mut self, axes: &Axes, mut emit: impl FnMut(GamepadEvent)) {
		use GamepadButton::{Down, L2, Left, R2, Right, Up};
		for (button, held) in [
			(Left, axes.hat.x < -0.5),
			(Right, axes.hat.x > 0.5),
			(Up, axes.hat.y < -0.5),
			(Down, axes.hat.y > 0.5),
			(L2, self.trigger(L2, axes.triggers[0])),
			(R2, self.trigger(R2, axes.triggers[1])),
		] {
			let bit = Self::bit(button);
			let was = (self.keys | self.axes) & bit != 0;
			if held {
				self.axes |= bit;
			} else {
				self.axes &= !bit;
			}
			let down = (self.keys | self.axes) & bit != 0;
			if down != was {
				emit(GamepadEvent::Button { button, down, repeat: false });
			}
		}
		for (stick, raw) in [(GamepadStick::Left, axes.left), (GamepadStick::Right, axes.right)] {
			let at = live(raw);
			let last = &mut self.sticks[stick as usize];
			let rests = at == Vec2::ZERO;
			if (rests && *last != Vec2::ZERO) || (!rests && (at - *last).length() >= STICK_STEP) {
				*last = at;
				emit(GamepadEvent::Stick { stick, at });
			}
		}
	}

	/// Whether an analog trigger at `value` holds `button`.
	const fn trigger(&self, button: GamepadButton, value: f32) -> bool {
		let (press, release) = TRIGGER;
		let threshold = if self.axes & Self::bit(button) != 0 {
			release
		} else {
			press
		};
		value >= threshold
	}

	/// The window lost the controller: everything held comes up, and the
	/// sticks to rest.
	pub fn release(&mut self, mut emit: impl FnMut(GamepadEvent)) {
		let held = std::mem::take(&mut self.keys) | std::mem::take(&mut self.axes);
		for button in GamepadButton::ALL {
			if held & Self::bit(button) != 0 {
				emit(GamepadEvent::Button { button, down: false, repeat: false });
			}
		}
		for stick in [GamepadStick::Left, GamepadStick::Right] {
			if std::mem::take(&mut self.sticks[stick as usize]) != Vec2::ZERO {
				emit(GamepadEvent::Stick { stick, at: Vec2::ZERO });
			}
		}
	}
}

/// A stick's raw position without its dead zone: zero inside it, then rising
/// from its edge to one, so slow travel stays possible.
#[cfg(any(target_os = "android", test))]
fn live(raw: Vec2) -> Vec2 {
	let length = raw.length();
	if length <= DEAD_ZONE {
		return Vec2::ZERO;
	}
	raw * (((length - DEAD_ZONE) / (1.0 - DEAD_ZONE)).min(1.0) / length)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// What `axes` makes of `pad`.
	fn moved(pad: &mut Pad, axes: Axes) -> Vec<GamepadEvent> {
		let mut events = Vec::new();
		pad.motion(&axes, |event| events.push(event));
		events
	}

	const fn button(button: GamepadButton, down: bool) -> GamepadEvent {
		GamepadEvent::Button { button, down, repeat: false }
	}

	#[test]
	fn a_trigger_reported_as_key_and_axis_presses_once() {
		let mut pad = Pad::default();
		let pulled = Axes { triggers: [0.0, 0.9], ..Axes::default() };
		assert_eq!(moved(&mut pad, pulled), [button(GamepadButton::R2, true)]);
		assert_eq!(pad.key(GamepadButton::R2, true, false), None, "the axis already pressed it");
		assert_eq!(pad.key(GamepadButton::R2, false, false), None, "the axis still holds it");
		assert_eq!(moved(&mut pad, Axes::default()), [button(GamepadButton::R2, false)]);
	}

	#[test]
	fn a_trigger_resting_near_its_threshold_does_not_chatter() {
		let mut pad = Pad::default();
		let at = |value| Axes { triggers: [value, 0.0], ..Axes::default() };
		assert_eq!(moved(&mut pad, at(0.45)), []);
		assert_eq!(moved(&mut pad, at(0.52)), [button(GamepadButton::L2, true)]);
		assert_eq!(moved(&mut pad, at(0.45)), []);
		assert_eq!(moved(&mut pad, at(0.2)), [button(GamepadButton::L2, false)]);
	}

	#[test]
	fn a_hat_presses_the_directional_pad() {
		let mut pad = Pad::default();
		let hat = |x, y| Axes { hat: Vec2::new(x, y), ..Axes::default() };
		assert_eq!(moved(&mut pad, hat(-1.0, 0.0)), [button(GamepadButton::Left, true)]);
		assert_eq!(moved(&mut pad, hat(0.0, 1.0)), [
			button(GamepadButton::Left, false),
			button(GamepadButton::Down, true),
		]);
	}

	#[test]
	fn sticks_rest_in_their_dead_zone_and_reach_their_full_throw() {
		let mut pad = Pad::default();
		let left = |x, y| Axes { left: Vec2::new(x, y), ..Axes::default() };
		assert_eq!(moved(&mut pad, left(0.1, 0.05)), [], "drift");
		let full = moved(&mut pad, left(0.0, 1.0));
		assert_eq!(full, [GamepadEvent::Stick {
			stick: GamepadStick::Left,
			at:    Vec2::new(0.0, 1.0),
		}]);
		assert_eq!(moved(&mut pad, left(0.0, 0.999)), [], "jitter");
		assert_eq!(moved(&mut pad, left(0.0, 0.1)), [GamepadEvent::Stick {
			stick: GamepadStick::Left,
			at:    Vec2::ZERO,
		}]);
	}

	#[test]
	fn losing_the_controller_lets_go_of_everything() {
		let mut pad = Pad::default();
		pad.key(GamepadButton::L2, true, false);
		moved(&mut pad, Axes { right: Vec2::new(1.0, 0.0), ..Axes::default() });
		let mut events = Vec::new();
		pad.release(|event| events.push(event));
		assert_eq!(events, [button(GamepadButton::L2, false), GamepadEvent::Stick {
			stick: GamepadStick::Right,
			at:    Vec2::ZERO,
		}]);
		pad.release(|event| panic!("nothing is held any more, yet {event:?}"));
	}
}
