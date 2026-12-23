//! The device's back camera as a stream of frames (reading codes held up to
//! it, a live preview).
//!
//! [`open`] starts the camera and hands each frame it keeps up with to a
//! [`Sink`] on a thread of the camera's: the sensor's picture turned upright,
//! cropped and scaled as the caller's [`CameraConfig`] asks, as luma (to
//! decode) and premultiplied RGBA (to show) when asked. Frames the sink is
//! too slow for are skipped, never queued. Dropping the [`Camera`] stops it.
//!
//! Android (`camera2`) and iOS (`AVFoundation`) ask the user first
//! ([`access`], [`request_access`]). Elsewhere [`present`] is false and
//! [`open`] fails with [`CameraError::Unsupported`].

use std::fmt;

/// Whether this device has a camera [`open`] can start.
#[cfg(not(target_os = "android"))]
pub const fn present() -> bool {
	cfg!(not(hosts))
}

/// Whether this device has a camera [`open`] can start: a TV or a game
/// handheld may have none.
#[cfg(target_os = "android")]
pub fn present() -> bool {
	imp::present()
}

/// The frames [`open`] hands over: which part of the picture, how large and
/// in which pixel formats. Read once, when the camera opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraConfig {
	/// Which part of the upright picture a frame shows.
	pub crop:     Crop,
	/// The longest side a frame is scaled down to, in pixels (the cameras
	/// stream 1280×720).
	pub max_side: u32,
	/// Whether frames carry [`Frame::luma`].
	pub luma:     bool,
	/// Whether frames carry [`Frame::rgba`].
	pub rgba:     bool,
}

/// Which part of the picture a frame shows ([`CameraConfig::crop`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Crop {
	/// The whole picture.
	Full,
	/// The center square.
	CenterSquare,
}

/// One upright frame.
pub struct Frame {
	/// Its width, in pixels.
	pub width:  u32,
	/// Its height, in pixels.
	pub height: u32,
	/// One byte of luma per pixel, rows `width` bytes apart; empty unless
	/// [`CameraConfig::luma`].
	pub luma:   Vec<u8>,
	/// Four bytes of premultiplied, opaque RGBA per pixel, rows `width * 4`
	/// bytes apart; empty unless [`CameraConfig::rgba`].
	pub rgba:   Vec<u8>,
}

impl fmt::Debug for Frame {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Frame")
			.field("width", &self.width)
			.field("height", &self.height)
			.finish_non_exhaustive()
	}
}

/// What takes the frames, on a thread of the camera's.
pub type Sink = Box<dyn FnMut(Frame) + Send>;

/// Why the camera did not start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CameraError {
	/// This target has no camera support ([`present`]).
	Unsupported,
	/// The user has not let the app use the camera ([`access`]).
	Denied,
	/// The device has no camera.
	NoCamera,
	/// The system failed to start it.
	Failed(String),
}

impl fmt::Display for CameraError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Unsupported => f.write_str(&stencil_i18n::tr!("camera.unsupported")),
			Self::Denied => f.write_str(&stencil_i18n::tr!("camera.denied")),
			Self::NoCamera => f.write_str(&stencil_i18n::tr!("camera.no_camera")),
			Self::Failed(why) => f.write_str(&stencil_i18n::tr!("camera.failed", why = why)),
		}
	}
}

impl std::error::Error for CameraError {}

/// A running camera; dropping it stops the camera, after which the sink
/// hears no more frames.
pub struct Camera {
	#[allow(dead_code, reason = "held for its Drop")]
	inner: imp::Camera,
}

impl fmt::Debug for Camera {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("Camera")
	}
}

/// Starts the back camera (else the first one), handing its frames, as
/// `config` describes them, to `sink`.
///
/// # Errors
/// [`CameraError::Denied`] without the permission, else when the target has
/// no support, the device no camera, or the system fails to start it.
pub fn open(
	config: CameraConfig,
	sink: impl FnMut(Frame) + Send + 'static,
) -> Result<Camera, CameraError> {
	imp::open(config, sink).map(|inner| Camera { inner })
}

/// Whether the app may use the camera (never prompts). True where no
/// permission gates it.
#[cfg(hosts)]
pub const fn access() -> bool {
	imp::access()
}

/// Whether the app may use the camera (never prompts): the system's
/// camera permission.
#[cfg(not(hosts))]
pub fn access() -> bool {
	imp::access()
}

/// Asks the user to let the app use the camera; `done` hears the answer on
/// some thread. Answers at once when the app already may, or the system
/// will not ask again.
pub fn request_access(done: impl FnOnce(bool) + Send + 'static) {
	imp::request_access(done);
}

/// A YUV 4:2:0 picture's planes, as cameras hand them over: chroma at half
/// the resolution in both directions, interleaved or not (`uv_pixel`).
#[cfg_attr(hosts, allow(dead_code, reason = "only mobile cameras convert; tested everywhere"))]
pub(crate) struct Planes<'a> {
	/// The picture's width, in pixels.
	pub width:    u32,
	/// Its height.
	pub height:   u32,
	/// Luma.
	pub y:        &'a [u8],
	/// Bytes between luma rows.
	pub y_row:    usize,
	/// Cb.
	pub u:        &'a [u8],
	/// Cr.
	pub v:        &'a [u8],
	/// Bytes between chroma rows.
	pub uv_row:   usize,
	/// Bytes between chroma samples in a row.
	pub uv_pixel: usize,
}

/// `planes` turned clockwise by `rotation` degrees (0, 90, 180 or 270;
/// others count as 0), cropped and scaled as `config` asks (the longest side
/// at most [`CameraConfig::max_side`]). Full-range BT.601, as camera YUV is;
/// bytes missing from a plane read as black luma and neutral chroma.
#[cfg_attr(hosts, allow(dead_code, reason = "only mobile cameras convert; tested everywhere"))]
pub(crate) fn frame(planes: &Planes<'_>, rotation: u32, config: CameraConfig) -> Frame {
	let (width, height) = (planes.width as usize, planes.height as usize);
	// The crop, in the sensor's orientation.
	let (cw, ch) = match config.crop {
		Crop::Full => (width, height),
		Crop::CenterSquare => {
			let n = width.min(height);
			(n, n)
		},
	};
	let x0 = (width - cw) / 2;
	let y0 = (height - ch) / 2;
	// The crop upright, then scaled.
	let (uw, uh) = if matches!(rotation, 90 | 270) {
		(ch, cw)
	} else {
		(cw, ch)
	};
	let long = uw.max(uh);
	let side = long.min(config.max_side as usize);
	let (ow, oh) =
		((uw * side).checked_div(long).unwrap_or(0), (uh * side).checked_div(long).unwrap_or(0));
	if ow == 0 || oh == 0 {
		return Frame { width: 0, height: 0, luma: Vec::new(), rgba: Vec::new() };
	}
	let mut luma = Vec::with_capacity(if config.luma { ow * oh } else { 0 });
	let mut rgba = Vec::with_capacity(if config.rgba { ow * oh * 4 } else { 0 });
	for oy in 0..oh {
		let b = oy * uh / oh;
		for ox in 0..ow {
			let a = ox * uw / ow;
			let (u, v) = match rotation {
				90 => (b, ch - 1 - a),
				180 => (cw - 1 - a, ch - 1 - b),
				270 => (cw - 1 - b, a),
				_ => (a, b),
			};
			let (sx, sy) = (x0 + u, y0 + v);
			let y = planes.y.get(sy * planes.y_row + sx).copied().unwrap_or(0);
			if config.luma {
				luma.push(y);
			}
			if config.rgba {
				let c = (sy / 2) * planes.uv_row + (sx / 2) * planes.uv_pixel;
				let cb = planes.u.get(c).copied().unwrap_or(128);
				let cr = planes.v.get(c).copied().unwrap_or(128);
				rgba.extend_from_slice(&rgb(y, cb, cr));
			}
		}
	}
	Frame { width: ow as u32, height: oh as u32, luma, rgba }
}

/// Full-range BT.601 `y`, `cb`, `cr` as opaque RGBA (16.16 fixed point).
fn rgb(y: u8, cb: u8, cr: u8) -> [u8; 4] {
	let y = i32::from(y) << 16;
	let cb = i32::from(cb) - 128;
	let cr = i32::from(cr) - 128;
	let clamp = |v: i32| ((v + (1 << 15)) >> 16).clamp(0, 255) as u8;
	[clamp(y + 91_881 * cr), clamp(y - 22_554 * cb - 46_802 * cr), clamp(y + 116_130 * cb), 255]
}

#[cfg(target_os = "android")]
use crate::android::camera as imp;
#[cfg(target_os = "ios")]
use crate::ios::camera as imp;

#[cfg(hosts)]
mod imp {
	use super::{CameraConfig, CameraError, Frame};

	/// No camera here.
	pub struct Camera;

	pub fn open(
		_config: CameraConfig,
		_sink: impl FnMut(Frame) + Send + 'static,
	) -> Result<Camera, CameraError> {
		Err(CameraError::Unsupported)
	}

	pub const fn access() -> bool {
		false
	}

	pub fn request_access(done: impl FnOnce(bool) + Send) {
		done(false);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A 4×2 picture whose luma counts up row by row, chroma neutral.
	fn picture(y: &[u8]) -> Planes<'_> {
		Planes {
			width: 4,
			height: 2,
			y,
			y_row: 4,
			u: &[128; 2],
			v: &[128; 2],
			uv_row: 2,
			uv_pixel: 1,
		}
	}

	/// Square luma and RGBA frames of at most `max_side`.
	fn square(max_side: u32) -> CameraConfig {
		CameraConfig { crop: Crop::CenterSquare, max_side, luma: true, rgba: true }
	}

	/// The center square is cropped and turned the way the sensor says,
	/// clockwise: what was the crop's bottom-left ends up top-left at 90°.
	#[test]
	fn the_center_square_turns_clockwise() {
		let y = [0, 1, 2, 3, 4, 5, 6, 7];
		let p = picture(&y);
		assert_eq!(frame(&p, 0, square(720)).luma, [1, 2, 5, 6]);
		assert_eq!(frame(&p, 90, square(720)).luma, [5, 1, 6, 2]);
		assert_eq!(frame(&p, 180, square(720)).luma, [6, 5, 2, 1]);
		assert_eq!(frame(&p, 270, square(720)).luma, [2, 6, 1, 5]);
	}

	/// The whole picture turns too, its sides swapping at 90° and 270°.
	#[test]
	fn the_full_picture_turns_clockwise() {
		let y = [0, 1, 2, 3, 4, 5, 6, 7];
		let p = picture(&y);
		let full = CameraConfig { crop: Crop::Full, ..square(720) };
		let upright = frame(&p, 0, full);
		assert_eq!((upright.width, upright.height), (4, 2));
		assert_eq!(upright.luma, y);
		let turned = frame(&p, 90, full);
		assert_eq!((turned.width, turned.height), (2, 4));
		assert_eq!(turned.luma, [4, 0, 5, 1, 6, 2, 7, 3]);
		assert_eq!(frame(&p, 180, full).luma, [7, 6, 5, 4, 3, 2, 1, 0]);
		assert_eq!(frame(&p, 270, full).luma, [3, 7, 2, 6, 1, 5, 0, 4]);
	}

	/// Big pictures come down to the longest side asked for, in the formats
	/// asked for.
	#[test]
	fn frames_scale_down_to_the_side_asked_for() {
		let y = [0, 1, 2, 3, 4, 5, 6, 7];
		let small = frame(&picture(&y), 0, square(1));
		assert_eq!(
			(small.width, small.height, small.luma.as_slice(), small.rgba.len()),
			(1, 1, &[1][..], 4)
		);
		let full =
			CameraConfig { crop: Crop::Full, max_side: 2, luma: true, rgba: false };
		let halved = frame(&picture(&y), 0, full);
		assert_eq!((halved.width, halved.height), (2, 1));
		assert_eq!(halved.luma, [0, 2]);
		assert!(halved.rgba.is_empty());
	}

	/// Neutral chroma is gray; full-range red and blue land where BT.601
	/// puts them; every pixel is opaque.
	#[test]
	fn yuv_converts_as_full_range_bt601() {
		assert_eq!(rgb(128, 128, 128), [128, 128, 128, 255]);
		assert_eq!(rgb(0, 128, 128), [0, 0, 0, 255]);
		assert_eq!(rgb(255, 128, 128), [255, 255, 255, 255]);
		assert_eq!(rgb(76, 85, 255), [254, 0, 0, 255]);
		assert_eq!(rgb(29, 255, 107), [0, 0, 254, 255]);
	}

	/// Short planes read as black and neutral instead of panicking.
	#[test]
	fn short_planes_read_as_black() {
		let p = Planes {
			width:    2,
			height:   2,
			y:        &[],
			y_row:    2,
			u:        &[],
			v:        &[],
			uv_row:   1,
			uv_pixel: 1,
		};
		assert_eq!(frame(&p, 0, square(720)).rgba, [0, 0, 0, 255].repeat(4));
	}
}
