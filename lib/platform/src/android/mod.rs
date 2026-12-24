//! `NativeActivity` host: the activity's window, and one more on the other
//! screen of a device with two.
//!
//! The activity's `ANativeWindow` is the GPU surface, and its looper the event
//! loop (`android-activity`). The app's `android_main` hands the activity over
//! ([`init`]) before [`run`](crate::run). On a handheld with a second built-in
//! screen ([`Host::second_screen`]), [`Host::open_window`] shows a window of
//! its own app there (`second`), on the same thread and loop; hardware keys,
//! controllers, text input and the activity's services stay with the first.
//!
//! The system destroys the window whenever the app leaves the screen and
//! creates a new one when it returns: the app hears
//! [`App::surface_destroyed`](crate::App::surface_destroyed) and
//! [`App::surface_created`](crate::App::surface_created) around it, and no
//! frame is drawn meanwhile. Frames run while the activity is visible
//! (started), focused or not: a paused activity beside another in split
//! screen, under a permission dialog or in picture-in-picture still
//! animates. `NativeActivity`'s surface includes the system
//! bars; its content rectangle defines the visible view inside that surface
//! and above the software keyboard (`adjustResize`).
//!
//! Input: fingers and styluses are touch and pen pointers through the iOS
//! host's gesture recognizer (a second finger pinches or swipes unless the
//! document asked for raw touches), a mouse is the mouse, its wheel
//! scrolls. A controller's buttons and sticks arrive as
//! [`Event::Gamepad`](crate::Event::Gamepad); what the app leaves goes on to
//! the system, whose directional pad moves as arrow keys do. Hardware keys
//! arrive with their evdev scan codes mapped to
//! physical codes as on Linux, under the PC keymap; Back is navigation, with
//! Escape as the fallback when the app does not take it. The
//! `StencilActivity` `NativeActivity` subclass adds a non-drawing editor view
//! for IME commits, composition and editing actions. Over a field the host
//! reads ([`TextInput::field`](crate::TextInput::field)) its buffer mirrors
//! the field, and the input method's edits arrive as selections of the
//! range they replace (`field`); elsewhere (terminals) it mirrors only
//! uncommitted text, plus the tail of what it committed to measure the
//! input method's deletions in. The system's floating text toolbar is the
//! edit menu, and `Magnifier` the loupe. Touches that
//! begin in the system Back gesture's edge insets are held until the system
//! declines them (a lift, vertical movement, a second finger, a brief rest
//! that makes it a press, long presses included), then replayed
//! with their original times; the system taking Back drops them. The system
//! clipboard carries text, HTML and a copied picture through
//! `ClipboardManager` (`clipboard`), and haptics
//! play through `View.performHapticFeedback` (`haptics`). Notifications are
//! `NotificationManager`'s, posted by the activity's Java side, whose taps
//! and buttons come back as clicks (`notify`). What a remote host pushes
//! arrives through Firebase Cloud Messaging, shown by a Java service that
//! needs no native code, so also while the app does not run (`push`). A
//! host's live activity is an ongoing notification, a Live Update on
//! Android 16, which the app and that service both keep (`live`). The
//! activity's resume, pause and stop are the app's phases ([`AppPhase`]).
//! An open dialog is the system's photo picker, camera app or document
//! picker, answered with contents instead of paths (`picker`). Speech to text
//! is the device's recognizer app's (`speech`). There is no
//! native menu sheet, save dialog, message box, web view or accessibility
//! adapter yet. The back camera streams through camera2 (`crate::camera`).

#[cfg(feature = "associations")]
pub mod associations;
mod boot;
#[cfg(feature = "locale")]
pub(crate) use boot::property;
#[cfg(feature = "camera")]
pub(crate) mod camera;
mod clipboard;
pub mod device;
mod field;
mod frame;
#[path = "../ios/gesture.rs"]
#[allow(dead_code, reason = "Apple Pencil's helpers have no use on Android")]
mod gesture;
mod haptics;
mod hint;
mod host;
mod ime;
mod input;
#[cfg(feature = "notifications")]
mod live;
#[cfg(feature = "notifications")]
mod notify;
mod picker;
#[cfg(feature = "notifications")]
mod push;
mod second;
#[cfg(feature = "secrets")]
pub mod secrets;
#[cfg(feature = "share")]
mod share;
#[cfg(feature = "speech")]
mod speech;
#[cfg(feature = "spelling")]
pub mod spelling;
pub mod storage;

use std::{
	cell::{Cell, RefCell},
	ffi::CStr,
	rc::Rc,
	sync::{
		Arc, OnceLock,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

/// The `NativeActivity` glue: what `android_main` receives.
pub use android_activity::AndroidApp;
use android_activity::{
	InputStatus, MainEvent, PollEvent,
	input::{InputEvent, Keycode, MetaState, MotionAction},
	ndk::native_window::NativeWindow,
};
pub use host::{Host, Proxy, Window};
use jni::{JavaVM, jni_sig, jni_str, objects::JObject};
use parking_lot::Mutex;

use crate::{
	App, AppPhase, DSize, DVec2, DialogResult, Event, PowerEvent, Vec2, WindowOptions,
	conventions::Press, gamepad::Pad, menu::Entry,
};

/// The activity `android_main` received.
static ACTIVITY: OnceLock<AndroidApp> = OnceLock::new();

/// The command line [`init`] found.
static ARGS: OnceLock<Vec<String>> = OnceLock::new();

/// Screen measures in dp from the activity's `Resources` configuration:
/// `[smallestScreenWidthDp, screenWidthDp, screenHeightDp]` (`0` when
/// undefined). Updated on launch and every configuration change.
static SCREEN_DP: Mutex<[i32; 3]> = Mutex::new([0; 3]);

/// Readies the process for the app and hands the host the activity
/// `android_main` received; call it first thing there, before
/// [`run`](crate::run).
///
/// An app has no home directory: `HOME` becomes the app's internal storage
/// (where `~/.config` and the like go) and `TMPDIR` its cache. Standard
/// output and error, which Android discards, go to logcat under `log_tag`.
/// HTTPS clients get Android's trust manager (`rustls-platform-verifier`).
///
/// A debuggable APK (`tools/android/build.sh --debuggable`) also takes a
/// developer's launch options from the system properties
/// `debug.<log_tag>.env` and `debug.<log_tag>.args`: environment variables
/// and the command line ([`args`]), as `adb shell setprop debug.tern.args
/// '--control 7878'` sets them.
///
/// The APK's activity must be `StencilActivity` (packaged by
/// `tools/android/build.sh`): besides the input method's editor, its
/// pre-draw gate holds the launch screen until the first native present,
/// without blocking Java layout or lifecycle callbacks. An app that takes
/// longer than Android waits for a window gets one that looks the same.
///
/// # Panics
/// When the certificate verifier cannot reach the activity through JNI.
///
/// # Example
/// ```ignore
/// #[unsafe(no_mangle)]
/// fn android_main(activity: AndroidApp) {
/// 	stencil_platform::android::init(activity, c"example");
/// 	stencil_platform::run(options, app);
/// }
/// ```
pub fn init(activity: AndroidApp, log_tag: &'static CStr) {
	// SAFETY: `android_main` runs before the app starts any thread, and the
	// activity's Java threads leave the environment alone.
	let args = unsafe {
		if let Some(files) = activity.internal_data_path() {
			boot::set_home(&files);
		}
		boot::dev_options(&activity, log_tag)
	};
	let _ = ARGS.set(args);
	boot::log_to_logcat(log_tag);
	boot::init_certificate_verifier(&activity).expect("initialize Android's certificate verifier");
	if ACTIVITY.set(activity).is_err() {
		tracing::warn!("activity already set");
	}
}

/// The activity [`init`] handed over.
pub fn activity() -> Option<&'static AndroidApp> {
	ACTIVITY.get()
}

/// Whether the activity's screen is a large one: a tablet, an unfolded
/// foldable, or a monitor in desktop mode or `DeX`. Its smallest width is at
/// least 600 dp, Android's own line between phone and tablet layouts
/// (`sw600dp`), whichever way the device is turned.
pub fn large_screen() -> bool {
	SCREEN_DP.lock()[0] >= 600
}

/// The screen as the activity's configuration measures it, in dp, none of it
/// changed by the software keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenDp {
	/// The screen's smallest width (`sw`), whichever way it is turned.
	pub smallest: i32,
	/// The window's width as the device is turned now (its part in split
	/// screen).
	pub width:    i32,
	/// The window's height as the device is turned now.
	pub height:   i32,
}

/// The screen's measures ([`ScreenDp`]): `None` before the activity is up or
/// while the system leaves one undefined.
pub fn screen_dp() -> Option<ScreenDp> {
	let [smallest, width, height] = *SCREEN_DP.lock();
	(smallest > 0 && width > 0 && height > 0).then_some(ScreenDp { smallest, width, height })
}

/// Values read from the activity's live `Resources` configuration.
struct ActivityConfig {
	/// `Configuration.densityDpi` (`0` is `DENSITY_DPI_UNDEFINED`).
	dpi:      i32,
	/// `Configuration.uiMode`.
	ui_mode:  i32,
	/// `Configuration.smallestScreenWidthDp` (`0` when undefined).
	smallest: i32,
	/// `Configuration.screenWidthDp` (`0` when undefined).
	width:    i32,
	/// `Configuration.screenHeightDp` (`0` when undefined).
	height:   i32,
}

/// Reads density, night mode and screen dp measures from the activity's
/// `Resources` configuration.
///
/// Not [`AndroidApp::config`]: the glue reads that from the `AAssetManager`
/// `NativeActivity` captured at creation, and a change of the activity's own
/// configuration (moving to another display, as between a phone and `DeX` or
/// folding and unfolding a foldable) gives the activity's resources a new asset
/// manager, leaving the captured one on the first display's values.
fn read_activity_config(activity: &AndroidApp) -> jni::errors::Result<ActivityConfig> {
	// SAFETY: the activity's VM pointer stays valid for the process.
	let vm = unsafe { JavaVM::from_raw(activity.vm_as_ptr().cast()) };
	vm.attach_current_thread(|env| {
		// SAFETY: the glue owns this global reference for the activity's
		// lifetime; `JObject` borrows it without deleting it.
		let activity = unsafe { JObject::from_raw(env, activity.activity_as_ptr().cast()) };
		let resources = env
			.call_method(
				&activity,
				jni_str!("getResources"),
				jni_sig!("()Landroid/content/res/Resources;"),
				&[],
			)?
			.l()?;
		let config = env
			.call_method(
				&resources,
				jni_str!("getConfiguration"),
				jni_sig!("()Landroid/content/res/Configuration;"),
				&[],
			)?
			.l()?;
		let dpi = env
			.get_field(&config, jni_str!("densityDpi"), jni_sig!("I"))?
			.i()?;
		let ui_mode = env
			.get_field(&config, jni_str!("uiMode"), jni_sig!("I"))?
			.i()?;
		let smallest = env
			.get_field(&config, jni_str!("smallestScreenWidthDp"), jni_sig!("I"))?
			.i()?;
		let width = env
			.get_field(&config, jni_str!("screenWidthDp"), jni_sig!("I"))?
			.i()?;
		let height = env
			.get_field(&config, jni_str!("screenHeightDp"), jni_sig!("I"))?
			.i()?;
		Ok(ActivityConfig { dpi, ui_mode, smallest, width, height })
	})
}

/// The app's command line, without the program name: Android gives an app
/// none, so it is empty but in a debuggable build a developer handed one
/// ([`init`]).
pub fn args() -> Vec<String> {
	ARGS.get().cloned().unwrap_or_default()
}

/// Seconds on `CLOCK_MONOTONIC`, the clock of input events' times.
pub(crate) fn now() -> f64 {
	let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
	// SAFETY: `clock_gettime` writes a `timespec` through a valid pointer.
	unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut time) };
	time.tv_sec as f64 + time.tv_nsec as f64 / 1e9
}

/// What Java answers for the app beyond its windows, each through a queue
/// the loop drains to the app in the activity's window.
pub(crate) struct Services {
	/// The Java input connection and its ordered edits.
	ime:    ime::Ime,
	/// The system pickers' answers.
	picker: picker::Picker,
	/// How the share sheets ended.
	#[cfg(feature = "share")]
	shares: share::Shares,
	/// The clicks on the app's notifications.
	#[cfg(feature = "notifications")]
	clicks: notify::Clicks,
	/// The push service's registration tokens.
	#[cfg(feature = "notifications")]
	tokens: push::Tokens,
	/// What the speech recognizer hears.
	#[cfg(feature = "speech")]
	speech: speech::Speech,
	/// The device's other screen, and the window opened on it.
	second: second::Second,
}

impl Services {
	/// The activity's, taking its Java side's answers from here on.
	fn new(activity: &AndroidApp) -> Self {
		Self {
			ime: ime::Ime::new(activity).expect("initialize Android's input connection"),
			picker: picker::Picker::new(activity).expect("take Android's picker answers"),
			#[cfg(feature = "share")]
			shares: share::Shares::new(activity).expect("take Android's share sheet answers"),
			#[cfg(feature = "notifications")]
			clicks: notify::Clicks::new(activity).expect("take Android's notification clicks"),
			#[cfg(feature = "notifications")]
			tokens: push::Tokens::new(activity).expect("take Android's push tokens"),
			#[cfg(feature = "speech")]
			speech: speech::Speech::new(activity).expect("take Android's speech recognition"),
			second: second::Second::new(activity).expect("watch for Android's second screen"),
		}
	}
}

/// What a window and its app's [`Host`] share.
pub(crate) struct State {
	/// The activity.
	activity:      AndroidApp,
	/// The activity's services; `None` in the window on the other screen.
	services:      Option<Services>,
	/// The other screen, in the window on it.
	screen:        Cell<Option<second::Screen>>,
	/// The window was not closed (the activity's never is).
	open:          Cell<bool>,
	/// Its native window, while it has one.
	window:        RefCell<Option<NativeWindow>>,
	/// The view's size in points.
	size:          Cell<DSize>,
	/// The full native surface's last measured size, in device pixels.
	surface_size:  Cell<[u32; 2]>,
	/// Visible content inside that surface, in device pixels.
	content:       Cell<[u32; 4]>,
	/// A content callback has supplied geometry for this surface size.
	content_valid: Cell<bool>,
	/// Device pixels per point.
	scale:         Cell<f64>,
	/// The night theme is in effect.
	dark:          Cell<bool>,
	/// Icon contrast last requested for the system bars.
	light_bars:    Cell<Option<bool>>,
	/// A frame was requested.
	frame:         Cell<bool>,
	/// Display-synchronized, on-demand frame callbacks.
	frames:        frame::Frames,
	/// User frame ceiling.
	frame_gate:    crate::FrameGate,
	/// The first successful native present has not released the launch screen.
	starting:      Cell<bool>,
	/// When a timed frame is due ([`now`]'s clock).
	due:           Cell<Option<f64>>,
	/// The activity's window has input focus.
	focused:       Cell<bool>,
	/// The app owns this Back press; repeats and its release stay consumed.
	back_taken:    Cell<bool>,
	/// The touch stream in progress began in a system Back gesture inset and
	/// is held until the system declines it.
	edge_touch:    RefCell<Option<input::EdgeTouch>>,
	/// What the controllers hold.
	pad:           RefCell<Pad>,
	/// The app took the last controller event; one it leaves goes to the
	/// system.
	pad_taken:     Cell<bool>,
	/// The focused input's element id while text input is on.
	text_input:    Cell<Option<u64>>,
	/// The software keyboard is shown.
	keyboard:      Cell<bool>,
	/// A finger tapped since text input last changed.
	touched:       Cell<bool>,
	/// The edit menu may be showing.
	edit_menu:     Cell<bool>,
	/// The window menu's resolved entries (accelerators).
	menu:          RefCell<Vec<Entry>>,
	/// Events posted during a callback, delivered after it.
	posted:        RefCell<Vec<Event>>,
	/// When the event being delivered happened.
	event_time:    Cell<Option<f64>>,
	/// Touch contacts and their gestures.
	fingers:       RefCell<gesture::Fingers>,
	/// The last mouse, touch or pen press (multi-click counting).
	last_press:    Cell<Option<Press>>,
	/// Where the mouse is, while over the view.
	mouse:         Cell<Option<DVec2>>,
	/// The mouse buttons held at its last event (`AMOTION_EVENT_BUTTON_*`).
	buttons:       Cell<u32>,
	/// Set while a [`Proxy::wake`] waits for the loop.
	wake_queued:   Arc<AtomicBool>,
}

impl State {
	/// The state of a window of `activity` before it exists: the activity's
	/// own, with its `services`, or the one on the other screen.
	fn new(activity: AndroidApp, services: Option<Services>) -> Self {
		// The launch screen is the activity's.
		let starting = services.is_some();
		Self {
			activity,
			services,
			screen: Cell::new(None),
			open: Cell::new(true),
			window: RefCell::new(None),
			size: Cell::new(DSize::default()),
			surface_size: Cell::new([0, 0]),
			content: Cell::new([0, 0, 0, 0]),
			content_valid: Cell::new(false),
			scale: Cell::new(1.0),
			dark: Cell::new(false),
			light_bars: Cell::new(None),
			frame: Cell::new(false),
			frames: frame::Frames::new(),
			frame_gate: crate::FrameGate::default(),
			starting: Cell::new(starting),
			due: Cell::new(None),
			focused: Cell::new(false),
			back_taken: Cell::new(false),
			edge_touch: RefCell::new(None),
			pad: RefCell::new(Pad::default()),
			pad_taken: Cell::new(false),
			text_input: Cell::new(None),
			keyboard: Cell::new(false),
			touched: Cell::new(false),
			edit_menu: Cell::new(false),
			menu: RefCell::new(Vec::new()),
			posted: RefCell::new(Vec::new()),
			event_time: Cell::new(None),
			fingers: RefCell::new(gesture::Fingers::default()),
			last_press: Cell::new(None),
			mouse: Cell::new(None),
			buttons: Cell::new(0),
			wake_queued: Arc::new(AtomicBool::new(false)),
		}
	}

	/// The activity's services, in its own window's state.
	///
	/// # Panics
	/// In the state of the window on the other screen, which has none.
	const fn services(&self) -> &Services {
		self
			.services
			.as_ref()
			.expect("the activity's window has its services")
	}

	/// The window is on `screen` now.
	fn on_screen(&self, screen: second::Screen) {
		self.screen.set(Some(screen));
		self.scale.set((f64::from(screen.dpi) / 160.0).max(0.5));
	}

	/// Asks for `window`'s screen to refresh as fast as it can, under the
	/// app's frame cap.
	fn vote_rate(&self, window: &NativeWindow) {
		let limit = self.frame_gate.limit();
		match self.screen.get() {
			Some(screen) => self.frames.vote(window, screen.hz, limit),
			None => self.frames.configure(&self.activity, window, limit),
		}
	}

	/// Posts `event` for delivery after the running callback.
	pub(crate) fn post(&self, event: Event) {
		self.posted.borrow_mut().push(event);
	}

	/// Shows or hides the software keyboard as text input and taps ask:
	/// shown once a finger tapped while text input is on.
	fn sync_keyboard(&self, tapped: bool) {
		let Some(services) = &self.services else {
			return;
		};
		let input = self.text_input.get().filter(|_| self.focused.get());
		let show = input.is_some() && (self.keyboard.get() || self.touched.get());
		self.keyboard.set(show);
		if services.ime.sync(&self.activity, input, show, tapped) {
			self.post(Event::Preedit { text: String::new(), cursor: None });
		}
	}

	/// Closes the edit menu if it may be showing.
	fn hide_edit_menu(&self) {
		if self.edit_menu.replace(false) {
			ime::on_ui_thread(&self.activity, "hide the edit menu", |env, activity| {
				env.call_method(activity, jni::jni_str!("hideEditMenu"), jni::jni_sig!("()V"), &[])?;
				Ok(())
			});
		}
	}

	/// View point `(x, y)` in the window's device pixels, where the native
	/// surface and the activity's views both start.
	fn window_px(&self, x: f32, y: f32) -> Vec2 {
		let [left, top, ..] = self.content.get();
		let scale = self.scale.get();
		let x = f64::from(left) + f64::from(x) * scale;
		let y = f64::from(top) + f64::from(y) * scale;
		Vec2::new(x as f32, y as f32)
	}

	/// Refreshes density scale, night mode and [`SCREEN_DP`] from the
	/// activity's `Resources` configuration ([`read_activity_config`]). Keeps
	/// the last values when the activity does not answer.
	fn read_config(&self) {
		/// `Configuration.UI_MODE_NIGHT_MASK`.
		const NIGHT_MASK: i32 = 0x30;
		/// `Configuration.UI_MODE_NIGHT_YES`.
		const NIGHT_YES: i32 = 0x20;
		match read_activity_config(&self.activity) {
			Ok(config) => {
				// 0 is `DENSITY_DPI_UNDEFINED`.
				let scale = if config.dpi > 0 {
					f64::from(config.dpi) / 160.0
				} else {
					1.0
				};
				self.scale.set(scale.max(0.5));
				self.dark.set((config.ui_mode & NIGHT_MASK) == NIGHT_YES);
				*SCREEN_DP.lock() = [config.smallest, config.width, config.height];
			},
			Err(error) => tracing::warn!(%error, "cannot read the activity's configuration"),
		}
	}

	/// Publishes content and surface geometry before app callbacks. A raw
	/// resize can arrive before the matching content rectangle: wait for
	/// that callback rather than showing the old viewport at the new size.
	fn measure(&self, content_changed: bool) -> Option<(DSize, f64)> {
		let window = self.window.borrow();
		let Some(window) = window.as_ref() else {
			if content_changed {
				self.content_valid.set(true);
			}
			return None;
		};
		let surface = [window.width().max(0) as u32, window.height().max(0) as u32];
		let previous = self.surface_size.replace(surface);
		if content_changed {
			self.content_valid.set(true);
		} else if previous != [0, 0] && previous != surface {
			self.content_valid.set(false);
		}
		let rect = self.activity.content_rect();
		let valid = self.content_valid.get()
			&& rect.left >= 0
			&& rect.top >= 0
			&& rect.right > rect.left
			&& rect.bottom > rect.top
			&& rect.right <= surface[0] as i32
			&& rect.bottom <= surface[1] as i32;
		let content = if self.services.is_none() {
			// The panel on the other screen hides that screen's system bars.
			[0, 0, surface[0], surface[1]]
		} else if valid {
			[
				rect.left as u32,
				rect.top as u32,
				(rect.right - rect.left) as u32,
				(rect.bottom - rect.top) as u32,
			]
		} else {
			[0, 0, 0, 0]
		};
		self.content.set(content);
		let scale = self.scale.get();
		let size = DSize { w: f64::from(content[2]) / scale, h: f64::from(content[3]) / scale };
		self.size.set(size);
		Some((size, scale))
	}

	/// Window-local native input as content-local logical coordinates.
	fn point(&self, x: f32, y: f32) -> DVec2 {
		let [left, top, ..] = self.content.get();
		let scale = self.scale.get();
		DVec2 {
			x: (f64::from(x) - f64::from(left)) / scale,
			y: (f64::from(y) - f64::from(top)) / scale,
		}
	}
}

/// A window the loop drives: the activity's, or the one on the other screen.
struct View {
	/// What the window and the app's handle share.
	state:    Rc<State>,
	/// The app.
	app:      Box<dyn App>,
	/// The app's handle.
	host:     Host,
	/// The main thread's performance hint session, where the system has
	/// hints.
	hints:    Option<Rc<hint::Hints>>,
	/// [`App::attached`] ran.
	attached: bool,
	/// The surface, content rectangle and scale last reported.
	reported: Option<([u32; 2], [u32; 4], f64)>,
}

/// The host's event loop around the apps of its windows.
struct Looper {
	/// The activity's window.
	main:    View,
	/// The window on the device's other screen, while the app has one open.
	second:  Option<View>,
	/// The activity is started: visible, whether or not it is resumed.
	visible: bool,
	/// The activity's latest phase, while the app has not attached to hear
	/// it.
	phase:   Option<AppPhase>,
	/// The activity was not destroyed.
	running: bool,
}

/// Runs `app` in the activity [`init`] handed over until the system
/// destroys it.
pub fn run(options: WindowOptions, app: Box<dyn App>) -> ! {
	let activity = ACTIVITY
		.get()
		.cloned()
		.expect("android_main must call stencil_platform::android::init before run");
	tracing::info!(title = %options.title, "app launched");
	let services = Services::new(&activity);
	let state = Rc::new(State::new(activity, Some(services)));
	state.read_config();
	let hints = hint::Hints::new(state.frames.period()).map(Rc::new);
	let mut looper = Looper {
		main:    View::new(state, app, hints),
		second:  None,
		visible: false,
		phase:   None,
		running: true,
	};
	while looper.running {
		looper.turn();
	}
	#[cfg(feature = "sound")]
	crate::sound::stop_all();
	tracing::info!("activity destroyed");
	// SAFETY: `_exit` takes no pointer and ends the process. `exit` would first
	// destroy the C++ statics that Android's own drawing threads still use,
	// which aborts it.
	unsafe { libc::_exit(0) }
}

impl View {
	/// `app` in the window of `state`, before the window has a surface.
	fn new(state: Rc<State>, app: Box<dyn App>, hints: Option<Rc<hint::Hints>>) -> Self {
		Self {
			host: Host::new(Rc::clone(&state)),
			state,
			app,
			hints,
			attached: false,
			reported: None,
		}
	}

	/// Whether it has visible content to draw into.
	fn drawable(&self) -> bool {
		self.attached
			&& self.state.window.borrow().is_some()
			&& !self.state.content.get()[2..].contains(&0)
	}

	/// When it next needs the loop without an event, if it does.
	fn due(&self, visible: bool) -> Option<f64> {
		let frame = self
			.state
			.due
			.get()
			.filter(|_| visible && self.drawable() && !self.state.frame.get());
		match (frame, input::edge_due(&self.state)) {
			(Some(frame), Some(edge)) => Some(frame.min(edge)),
			(frame, edge) => frame.or(edge),
		}
	}

	/// Delivers a wake that waits.
	fn wake(&mut self) {
		// The looper may return for something else with a wake queued (the
		// camera's callbacks run on this thread); while the flag stays set,
		// no proxy wakes the looper again.
		if self.attached && self.state.wake_queued.swap(false, Ordering::AcqRel) {
			self.app.wake(&mut self.host);
		}
	}

	/// Draws the requested frame when the display called back for one, and
	/// asks for its next callback while frames are requested.
	fn pace(&mut self, visible: bool) {
		if !(visible && self.drawable()) {
			self.state.frames.take();
			return;
		}
		if self.state.due.get().is_some_and(|due| due <= now()) {
			self.state.due.set(None);
			self.state.frame.set(true);
		}
		if let Some(time) = self.state.frames.take()
			&& self.state.frame.get()
			&& self
				.state
				.frame_gate
				.allows(time.target, 1e9 / self.state.frames.period() as f64)
		{
			// Arm the following vsync before rendering: a slow frame must not
			// miss both its deadline and the chance to receive the next tick.
			// If drawing goes idle, that one extra callback is simply consumed.
			self.state.frames.request();
			self.draw(time);
		}
		if self.state.frame.get() {
			self.state.frames.request();
		}
	}

	/// Delivers a held edge touch that rested long enough to be a press
	/// ([`input::release_resting`]).
	fn release_edge(&mut self) {
		for (event, time) in input::release_resting(&self.state, now()) {
			self.state.event_time.set(Some(time));
			self.dispatch(event);
		}
		self.state.event_time.set(None);
	}

	/// The window has a (new) native window: attaches the app to the first
	/// one, gives later ones to its surface, then sizes and draws.
	fn window_created(&mut self, window: NativeWindow) {
		tracing::debug!(
			width = window.width(),
			height = window.height(),
			second = self.state.services.is_none(),
			"window created"
		);
		self.state.vote_rate(&window);
		self.state.window.replace(Some(window));
		let _ = self.state.measure(false);
		self.reported = None;
		if self.attached {
			self.app.surface_created(&mut self.host);
		} else {
			self.attached = true;
			self.app.attached(&mut self.host);
		}
	}

	/// The native window is going away: the app drops its surface before the
	/// host lets go of the window.
	fn window_destroyed(&mut self) {
		tracing::debug!(second = self.state.services.is_none(), "window destroyed");
		if self.attached && self.state.window.borrow().is_some() {
			self.app.surface_destroyed(&mut self.host);
		}
		self.state.window.replace(None);
		self.state.frames.take();
	}

	/// The panel on the other screen has `window` as its surface, or gave the
	/// one it has another size.
	fn panel(&mut self, window: NativeWindow) {
		let known = self
			.state
			.window
			.borrow()
			.as_ref()
			.map(|had| had.ptr() == window.ptr());
		if known == Some(false) {
			self.window_destroyed();
		}
		if known != Some(true) {
			self.window_created(window);
		}
		self.measure(false);
	}

	/// Reports changed content, backing surface or density, then draws the
	/// frame [`App::resized`] promises.
	fn measure(&mut self, content_changed: bool) {
		let Some((size, scale)) = self.state.measure(content_changed) else {
			return;
		};
		let geometry = (self.state.surface_size.get(), self.state.content.get(), scale);
		if !self.attached || self.reported == Some(geometry) {
			return;
		}
		self.reported = Some(geometry);
		self.app.resized(&mut self.host, size.as_size(), scale);
		self.frame();
	}

	/// Lifecycle redraws are synchronous; animation frames use Choreographer.
	fn frame(&mut self) {
		self.state.frames.take();
		let now = now();
		self.draw(crate::FrameTime { now, target: now });
	}

	/// Draws once, consuming requests made before this frame but keeping any
	/// requests the app makes during it.
	fn draw(&mut self, time: crate::FrameTime) {
		if !self.drawable() {
			return;
		}
		self.state.frame.set(false);
		self.state.frame_gate.ran(time.target);
		let start = now();
		self.app.frame(&mut self.host, time);
		if let Some(hints) = &self.hints {
			hints.frame(self.state.frames.period(), now() - start);
		}
		self.deliver_posted();
	}

	/// Delivers `event` to the app, then what it posted meanwhile.
	fn dispatch(&mut self, event: Event) -> bool {
		if !self.attached {
			return false;
		}
		let consumed = self.app.event(&mut self.host, event);
		self.deliver_posted();
		consumed
	}

	/// Delivers `events`, each with when it happened.
	fn dispatch_timed(&mut self, events: Vec<(Event, f64)>) {
		for (event, time) in events {
			self.state.event_time.set(Some(time));
			self.dispatch(event);
		}
		self.state.event_time.set(None);
	}

	/// Delivers the events posted during callbacks, in order.
	fn deliver_posted(&mut self) {
		loop {
			let posted = std::mem::take(&mut *self.state.posted.borrow_mut());
			if posted.is_empty() {
				return;
			}
			for event in posted {
				self.app.event(&mut self.host, event);
			}
		}
	}

	/// Delivers controller `events`; whether the app takes the controller's.
	fn gamepad(&mut self, events: Vec<crate::GamepadEvent>) -> bool {
		for event in events {
			let taken = self.dispatch(Event::Gamepad(event));
			self.state.pad_taken.set(taken);
		}
		self.state.pad_taken.get()
	}

	/// The IME's commits, compositions and explicit keys, in one FIFO; then
	/// the field they left (or that they left it as it was) goes to the
	/// input connection.
	fn text_input(&mut self) {
		while let Some(edit) = self.state.services().ime.next() {
			match edit {
				ime::Edit::Text(text) => {
					if self.state.services().ime.composing.replace(false) {
						self.dispatch(Event::Preedit { text: String::new(), cursor: None });
					}
					// The software keyboard's Return in a multi-line field
					// commits a line break, alone or with the word it corrects
					// (Gboard's `call\n`): that text, then Enter, as on iOS.
					// Several lines are the keyboard's paste.
					let enter = text
						.strip_suffix('\n')
						.is_some_and(|line| !line.contains(['\n', '\r']));
					let mut text = text;
					if enter {
						text.pop();
					}
					if !text.is_empty() {
						self.dispatch(Event::Text(text));
					} else if !enter && self.state.services().ime.selected() {
						// Nothing replaces the field's selection: Backspace
						// deletes it in fields and in apps that keep the text
						// (a terminal's composer) alike.
						self.tap(Keycode::Del);
					}
					if enter {
						self.tap(Keycode::Enter);
					}
				},
				ime::Edit::Select { anchor, focus } => {
					if let Some((anchor, focus)) = self.state.services().ime.select(anchor, focus) {
						self.dispatch(Event::SelectText { anchor, focus });
					}
				},
				ime::Edit::Preedit { text, cursor } => {
					let composing = !text.is_empty();
					self.state.services().ime.composing.set(composing);
					self.dispatch(Event::Preedit { text, cursor: composing.then_some(cursor) });
				},
				ime::Edit::Delete { before, after } => {
					for (code, count) in [(Keycode::Del, before), (Keycode::ForwardDel, after)] {
						for _ in 0..count {
							self.tap(code);
						}
					}
				},
				ime::Edit::Command(command) => {
					self.dispatch(Event::Command(command));
				},
				ime::Edit::Key(key) => {
					let state = Rc::clone(&self.state);
					input::virtual_key(&state, key, |event| self.dispatch(event));
				},
			}
		}
		self.state.services().ime.push_field(&self.state.activity);
	}

	/// Presses and releases the key of `code` for the IME, typing nothing.
	fn tap(&mut self, code: Keycode) {
		for down in [true, false] {
			let key = input::VirtualKey { code, meta: MetaState(0), typed: None, down, repeat: false };
			let state = Rc::clone(&self.state);
			input::virtual_key(&state, key, |event| self.dispatch(event));
		}
	}

	/// Handles a key the panel on the other screen got; an untaken Back
	/// leaves the app, as [`Self::input_event`]'s does.
	fn panel_key(&mut self, press: input::PanelKey) {
		self.text_input();
		let back = press.key.code == Keycode::Back && !press.key.down;
		let state = Rc::clone(&self.state);
		let taken = input::panel_key(&state, press, |event| self.dispatch(event));
		if back && !taken {
			second::leave(&self.state.activity);
		}
	}

	/// Handles one input event of the activity's queue, with a `panel` on the
	/// other screen or none; whether the app took it (an untaken key goes on
	/// to the system: Back leaves the app).
	fn input_event(
		&mut self,
		activity: &AndroidApp,
		event: &InputEvent<'_>,
		panel: bool,
	) -> InputStatus {
		self.text_input();
		let taken = match event {
			InputEvent::MotionEvent(motion) if motion.source().is_joystick_class() => {
				let events = input::sticks(&self.state, &input::axes(motion));
				self.gamepad(events)
			},
			InputEvent::MotionEvent(motion) => {
				if motion.action() == MotionAction::Down {
					self.state.hide_edit_menu();
				}
				let events = input::motion(&self.state, motion);
				self.dispatch_timed(events);
				true
			},
			InputEvent::KeyEvent(key) => {
				let time = key.event_time() as f64 / 1e9;
				self.state.event_time.set(Some(time));
				let state = Rc::clone(&self.state);
				let taken = input::key(&state, activity, key, panel, |event| self.dispatch(event));
				self.state.event_time.set(None);
				taken
			},
			_ => false,
		};
		if taken {
			InputStatus::Handled
		} else {
			InputStatus::Unhandled
		}
	}
}

impl Looper {
	/// One turn: drains lifecycle, input and worker events before rendering
	/// a requested display callback. Further work waits for the next vsync.
	fn turn(&mut self) {
		let activity = self.main.state.activity.clone();
		activity.poll_events(self.timeout(), |event| self.poll_event(event));
		self.main.wake();
		if let Some(second) = &mut self.second {
			second.wake();
		}
		self.input(&activity);
		self.main.release_edge();
		self.main.text_input();
		self.arrivals();
		if self.main.state.services().ime.memory_short() {
			self.low_memory();
		}
		self.picked();
		#[cfg(feature = "share")]
		self.shared();
		#[cfg(feature = "notifications")]
		self.notification_clicks();
		#[cfg(feature = "notifications")]
		self.push_tokens();
		#[cfg(feature = "speech")]
		self.speech();
		self.second_screen();
		self.main.deliver_posted();
		self.main.pace(self.visible);
		if let Some(second) = &mut self.second {
			second.deliver_posted();
			second.pace(self.visible);
		}
	}

	/// The windows open, the activity's first.
	fn views(&self) -> impl Iterator<Item = &View> {
		std::iter::once(&self.main).chain(&self.second)
	}

	/// No zero-timeout loop while a display callback is pending: the looper
	/// wakes for that callback or input. Timers only arm another display frame;
	/// a resting edge touch is released on time, frame pending or not.
	fn timeout(&self) -> Option<Duration> {
		if self
			.views()
			.any(|view| !view.state.posted.borrow().is_empty())
		{
			return Some(Duration::ZERO);
		}
		let due = self
			.views()
			.filter_map(|view| view.due(self.visible))
			.reduce(f64::min);
		// The looper waits whole milliseconds and android-activity truncates:
		// a wait under one would poll without blocking, spinning a core until
		// it is due. Round up instead.
		due.map(|at| Duration::from_millis(((at - now()) * 1000.0).max(0.0).ceil() as u64))
	}

	/// Handles one event of the activity's looper.
	fn poll_event(&mut self, event: PollEvent<'_>) {
		if let PollEvent::Main(main) = event {
			self.main_event(main);
		}
	}

	/// Delivers `event` to the app of every window.
	fn tell(&mut self, event: Event) {
		if let Some(second) = &mut self.second {
			second.dispatch(event.clone());
		}
		self.main.dispatch(event);
	}

	/// Handles one lifecycle event.
	fn main_event(&mut self, event: MainEvent<'_>) {
		match event {
			MainEvent::InitWindow { .. } => self.window_created(),
			MainEvent::TerminateWindow { .. } => self.main.window_destroyed(),
			MainEvent::WindowResized { .. } | MainEvent::InsetsChanged { .. } => {
				self.main.measure(false);
			},
			MainEvent::ContentRectChanged { .. } => self.main.measure(true),
			MainEvent::ConfigChanged { .. } => {
				let state = Rc::clone(&self.main.state);
				let dark = state.dark.get();
				let screen = *SCREEN_DP.lock();
				state.read_config();
				state.frames.read_refresh(&state.activity);
				if state.dark.get() != dark {
					let dark = state.dark.get();
					if let Some(second) = &self.second {
						second.state.dark.set(dark);
					}
					self.tell(Event::Appearance { dark });
				}
				if *SCREEN_DP.lock() != screen {
					self.main.host.request_frame();
				}
				self.main.measure(false);
			},
			MainEvent::RedrawNeeded { .. } => {
				if self.main.state.window.borrow().is_some() {
					self.main.frame();
				}
			},
			MainEvent::GainedFocus => {
				self.main.state.focused.set(true);
				self.main.state.sync_keyboard(false);
				self.tell(Event::WindowFocus(true));
			},
			MainEvent::LostFocus => {
				let mut let_go = Vec::new();
				self
					.main
					.state
					.pad
					.borrow_mut()
					.release(|event| let_go.push(event));
				self.main.gamepad(let_go);
				self.main.state.focused.set(false);
				self.main.state.sync_keyboard(false);
				self.tell(Event::WindowFocus(false));
			},
			MainEvent::LowMemory => self.low_memory(),
			MainEvent::Start => {
				tracing::debug!("activity started");
				self.visible = true;
				self
					.main
					.state
					.frames
					.read_refresh(&self.main.state.activity);
				self.main.host.request_frame();
				if let Some(second) = &mut self.second {
					second.host.request_frame();
				}
			},
			MainEvent::Stop => {
				tracing::debug!("activity stopped");
				self.visible = false;
				self.main.state.frames.take();
				self.app_phase(AppPhase::Background);
			},
			MainEvent::Pause => {
				tracing::debug!("activity paused");
				#[cfg(feature = "camera")]
				camera::lifecycle(true);
				self.app_phase(AppPhase::Inactive);
			},
			MainEvent::Resume { .. } => {
				tracing::debug!("activity resumed");
				#[cfg(feature = "camera")]
				camera::lifecycle(false);
				self.app_phase(AppPhase::Active);
			},
			MainEvent::Destroy => self.running = false,
			_ => {},
		}
	}

	/// The system is short of memory: the apps let go of what they can make
	/// again ([`PowerEvent::LowMemory`]). Before one runs it has nothing to
	/// let go of.
	fn low_memory(&mut self) {
		tracing::warn!("low memory");
		self.tell(Event::Power(PowerEvent::LowMemory));
	}

	/// Tells the app where the activity now is for its user. The first
	/// resume comes before the first window: until the app is attached, the
	/// latest phase waits for it.
	fn app_phase(&mut self, phase: AppPhase) {
		if self.main.attached {
			self.tell(Event::AppPhase(phase));
		} else {
			self.phase = Some(phase);
		}
	}

	/// The activity has a (new) window.
	fn window_created(&mut self) {
		let Some(window) = self.main.state.activity.native_window() else {
			return;
		};
		self.main.window_created(window);
		if let Some(phase) = self.phase.take() {
			self.main.dispatch(Event::AppPhase(phase));
		}
		self.main.measure(false);
	}

	/// Takes over the window the app opened on the other screen, lets go of
	/// a closed one, and delivers what Java tells of that screen.
	fn second_screen(&mut self) {
		let main = Rc::clone(&self.main.state);
		let services = &main.services().second;
		if self
			.second
			.as_ref()
			.is_some_and(|view| !view.state.open.get())
		{
			self.close_second();
			second::show(&main.activity, false);
		}
		if let Some(second::Opening { state, app }) = services.opening.take() {
			// A window still open there makes way for the new one, on the
			// panel it had.
			self.close_second();
			self.second = Some(View::new(state, app, self.main.hints.clone()));
			second::show(&main.activity, true);
		}
		while let Some(news) = services.next() {
			match (news, &mut self.second) {
				(second::News::Screen(screen), view) => {
					services.screen.set(screen);
					if let Some((view, screen)) = view.as_mut().zip(screen) {
						view.state.on_screen(screen);
						view.measure(false);
					}
					self.tell(Event::DisplaysChanged);
				},
				(second::News::Surface(window), Some(view)) => view.panel(window),
				(second::News::Lost(held), Some(view)) => {
					view.window_destroyed();
					drop(held);
				},
				(second::News::Touches(touches), Some(view)) => {
					let events = input::touches(&view.state, &touches);
					view.dispatch_timed(events);
				},
				(second::News::Key(press), Some(_)) => self.main.panel_key(press),
				(second::News::Axes(axes), Some(_)) => {
					let events = input::sticks(&main, &axes);
					self.main.gamepad(events);
				},
				// Of a panel whose window the app closed.
				(_, None) => {},
			}
		}
	}

	/// Lets go of the window on the other screen: its app and surface first,
	/// then its native window.
	fn close_second(&mut self) {
		if let Some(mut view) = self.second.take() {
			view.window_destroyed();
			view.state.open.set(false);
		}
	}

	/// Delivers the links VIEW intents opened and the images SEND intents
	/// shared, once the app is attached (the launch intent's arrive before
	/// the window does).
	fn arrivals(&mut self) {
		if !self.main.attached {
			return;
		}
		while let Some(arrival) = self.main.state.services().ime.next_arrival() {
			let event = match arrival {
				ime::Arrival::Url(url) => Event::OpenUrl(url),
				ime::Arrival::Files(files) => Event::Received(files),
			};
			self.main.dispatch(event);
		}
	}

	/// Answers the system pickers' requests with what was picked.
	fn picked(&mut self) {
		while let Some((id, blobs)) = self.main.state.services().picker.next() {
			let result = DialogResult::Open { files: Vec::new(), blobs };
			self.main.dispatch(Event::Dialog { id, result });
		}
	}

	/// Delivers how the share sheets shown ended.
	#[cfg(feature = "share")]
	fn shared(&mut self) {
		while let Some(target) = self.main.state.services().shares.next() {
			self.main.dispatch(Event::ShareFinished(target));
		}
	}

	/// Delivers the clicks on the app's notifications, once the app is
	/// attached (the tap that launched the activity arrives before the
	/// window does).
	#[cfg(feature = "notifications")]
	fn notification_clicks(&mut self) {
		if !self.main.attached {
			return;
		}
		while let Some(click) = self.main.state.services().clicks.next() {
			tracing::debug!("notification click delivered");
			self.main.dispatch(click.event());
		}
	}

	/// Delivers the push service's registration tokens, and its refusals.
	#[cfg(feature = "notifications")]
	fn push_tokens(&mut self) {
		while let Some(answer) = self.main.state.services().tokens.next() {
			self.main.dispatch(Event::PushToken(answer));
		}
	}

	/// Delivers what the speech recognizer heard.
	#[cfg(feature = "speech")]
	fn speech(&mut self) {
		while let Some(heard) = self.main.state.services().speech.next() {
			self.main.dispatch(Event::Speech(heard));
		}
	}

	/// Handles the input events waiting in the activity's queue.
	fn input(&mut self, activity: &AndroidApp) {
		let Ok(mut events) = activity.input_events_iter() else {
			return;
		};
		let panel = self.second.is_some();
		while events.next(|event| self.main.input_event(activity, event, panel)) {}
	}
}
