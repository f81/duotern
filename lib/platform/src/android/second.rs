//! The device's other built-in screen (a handheld with two), and the one
//! window an app opens on it ([`Host::open_window`](super::Host::open_window)).
//!
//! The activity's Java side (`SecondScreen`) finds the screen through
//! `DisplayManager` and shows an Android `Presentation` on it. Its surface
//! and touches come here for the native loop, which runs the window's app on
//! the activity's thread beside the first.
//!
//! Hardware keys and controller buttons are the activity's window's,
//! whichever screen was touched last: where the system sends them to that
//! screen (it moves the focus there, or gives each screen its own), the panel
//! passes them on.
//!
//! The window outlives its surface: Java takes the panel away while the
//! activity is stopped and shows it again. When the screen itself goes, the
//! window waits for it.

use std::{
	cell::{Cell, RefCell},
	ffi::c_void,
	rc::Rc,
	sync::OnceLock,
	time::Duration,
};

use android_activity::{
	AndroidApp, AndroidAppWaker,
	input::{Keycode, MetaState, MotionAction, ToolType},
	ndk::native_window::NativeWindow,
};
use jni::{
	EnvUnowned, JavaVM, NativeMethod,
	errors::ThrowRuntimeExAndDefault,
	jni_sig, jni_str,
	objects::{JClass, JFloatArray, JIntArray, JObject, JValue},
	sys::{jboolean, jfloat, jint, jlong},
};
use stencil_math::Vec2;

use super::{
	State,
	ime::on_ui_thread,
	input::{PanelKey, VirtualKey},
};
use crate::{App, gamepad::Axes};

/// How long the UI thread waits for the native loop to let go of a surface
/// the system takes away. The loop holds a reference of its own, so drawing
/// past it fails instead of crashing; waiting only keeps that out of the log.
const LET_GO: Duration = Duration::from_millis(500);

/// The other screen, as the system measures it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Screen {
	/// Its size in pixels, as it is turned now.
	pub size: [u32; 2],
	/// Its density (`Configuration.densityDpi`).
	pub dpi:  u32,
	/// Its highest refresh rate at this size.
	pub hz:   f32,
}

/// One finger or stylus of [`Touches`].
#[derive(Clone, Copy, Debug)]
pub(super) struct Contact {
	/// `MotionEvent.getPointerId`.
	pub id:       i32,
	/// What touches.
	pub tool:     ToolType,
	/// Where, in the surface's pixels.
	pub x:        f32,
	/// See [`Self::x`].
	pub y:        f32,
	/// How hard.
	pub pressure: f32,
}

/// A `MotionEvent` on the other screen.
#[derive(Debug)]
pub(super) struct Touches {
	/// When, on [`super::now`]'s clock.
	pub time:     f64,
	/// What happened.
	pub action:   MotionAction,
	/// To which of [`Self::contacts`].
	pub index:    usize,
	/// Every finger down.
	pub contacts: Vec<Contact>,
}

/// What Java tells the native loop.
pub(super) enum News {
	/// The device has this other screen now, or none.
	Screen(Option<Screen>),
	/// The panel has this surface, or its surface has another size.
	Surface(NativeWindow),
	/// The panel's surface goes: the UI thread waits until this is dropped.
	Lost(flume::Sender<()>),
	/// Touches on the panel.
	Touches(Touches),
	/// A key or controller button while the panel has the focus.
	Key(PanelKey),
	/// Where the controller's sticks and triggers are now, likewise.
	Axes(Axes),
}

/// Java callbacks only enqueue; the native loop acts.
struct Bridge {
	news: flume::Sender<News>,
	wake: AndroidAppWaker,
}

static BRIDGE: OnceLock<Bridge> = OnceLock::new();

/// A window the app opened, for the loop to take over.
pub(super) struct Opening {
	/// The window's state, its handle's too.
	pub state: Rc<State>,
	/// What runs in it.
	pub app:   Box<dyn App>,
}

/// The native side of the activity's `SecondScreen`.
pub(super) struct Second {
	news:        flume::Receiver<News>,
	/// The other screen, while the device has one.
	pub screen:  Cell<Option<Screen>>,
	/// The window opened since the loop last looked.
	pub opening: RefCell<Option<Opening>>,
}

impl Second {
	/// Registers the native callbacks on the activity subclass the APK loads,
	/// and has Java watch for the screen.
	pub fn new(activity: &AndroidApp) -> jni::errors::Result<Self> {
		let (sender, news) = flume::unbounded();
		// SAFETY: the activity owns the VM for the process's lifetime.
		let vm = unsafe { JavaVM::from_raw(activity.vm_as_ptr().cast()) };
		vm.attach_current_thread(|env| -> jni::errors::Result<()> {
			// SAFETY: the activity glue owns this global reference; this
			// borrow neither deletes it nor escapes the attachment.
			let object = unsafe { JObject::from_raw(env, activity.activity_as_ptr().cast()) };
			let class = env.get_object_class(&object)?;
			// SAFETY: these static StencilActivity methods have the declared
			// JNI argument and return types.
			unsafe {
				env.register_native_methods(class, &[
					NativeMethod::from_raw_parts(
						jni_str!("nativeSecondScreen"),
						jni_str!("(IIIF)V"),
						native_second_screen as *mut c_void,
					),
					NativeMethod::from_raw_parts(
						jni_str!("nativeSecondSurface"),
						jni_str!("(Landroid/view/Surface;)V"),
						native_second_surface as *mut c_void,
					),
					NativeMethod::from_raw_parts(
						jni_str!("nativeSecondTouch"),
						jni_str!("(JII[I[I[F)V"),
						native_second_touch as *mut c_void,
					),
					NativeMethod::from_raw_parts(
						jni_str!("nativeSecondKey"),
						jni_str!("(ZIIIIIZ)V"),
						native_second_key as *mut c_void,
					),
					NativeMethod::from_raw_parts(
						jni_str!("nativeSecondAxes"),
						jni_str!("([F)V"),
						native_second_axes as *mut c_void,
					),
				])?;
			}
			Ok(())
		})?;
		assert!(
			BRIDGE
				.set(Bridge { news: sender, wake: activity.create_waker() })
				.is_ok(),
			"only one NativeActivity may use the second screen"
		);
		on_ui_thread(activity, "watch for a second screen", |env, activity| {
			env.call_method(activity, jni_str!("watchSecondScreen"), jni_sig!("()V"), &[])?;
			Ok(())
		});
		Ok(Self { news, screen: Cell::new(None), opening: RefCell::new(None) })
	}

	/// The next thing Java told.
	pub fn next(&self) -> Option<News> {
		self.news.try_recv().ok()
	}
}

/// Has Java show the panel whenever the other screen and the activity are
/// there (`open`), or take it away.
pub(super) fn show(activity: &AndroidApp, open: bool) {
	on_ui_thread(activity, "show the second screen's window", move |env, activity| {
		env.call_method(activity, jni_str!("openSecondScreen"), jni_sig!("(Z)V"), &[JValue::Bool(
			open,
		)])?;
		Ok(())
	});
}

/// Leaves the app, as a Back the app has no use for does.
pub(super) fn leave(activity: &AndroidApp) {
	on_ui_thread(activity, "leave the app", |env, activity| {
		env.call_method(activity, jni_str!("onBackPressed"), jni_sig!("()V"), &[])?;
		Ok(())
	});
}

/// Enqueues `news` and wakes the loop; whether it runs.
fn tell(news: News) -> bool {
	let Some(bridge) = BRIDGE.get() else {
		return false;
	};
	let told = bridge.news.send(news).is_ok();
	if told {
		bridge.wake.wake();
	}
	told
}

/// Called only by StencilActivity.nativeSecondScreen on its UI thread: the
/// device's other screen, or none (`width` 0).
extern "system" fn native_second_screen<'local>(
	_env: EnvUnowned<'local>,
	_class: JClass<'local>,
	width: jint,
	height: jint,
	dpi: jint,
	hz: jfloat,
) {
	let positive = |value: jint| u32::try_from(value).ok().filter(|value| *value > 0);
	let screen = positive(width)
		.zip(positive(height))
		.zip(positive(dpi))
		.map(|((width, height), dpi)| Screen { size: [width, height], dpi, hz });
	tell(News::Screen(screen));
}

/// Called only by StencilActivity.nativeSecondSurface on its UI thread: the
/// panel's surface, new or resized, or (null) that it goes when this returns.
extern "system" fn native_second_surface<'local>(
	mut env: EnvUnowned<'local>,
	_class: JClass<'local>,
	surface: JObject<'local>,
) {
	env.with_env(|env| -> jni::errors::Result<()> {
		if surface.is_null() {
			let (held, gone) = flume::bounded::<()>(0);
			if tell(News::Lost(held)) {
				// Err either way: dropped once let go, or out of time.
				let _ = gone.recv_timeout(LET_GO);
			}
			return Ok(());
		}
		// SAFETY: `env` is this thread's and `surface` the live
		// android.view.Surface the panel passed; the window returned holds a
		// reference of its own.
		let window =
			unsafe { NativeWindow::from_surface(env.get_raw().cast(), surface.as_raw().cast()) };
		if let Some(window) = window {
			tell(News::Surface(window));
		} else {
			tracing::warn!("the second screen's surface has no native window");
		}
		Ok(())
	})
	.resolve::<ThrowRuntimeExAndDefault>();
}

/// Called only by StencilActivity.nativeSecondKey on its UI thread, for each
/// `KeyEvent` of the panel but the system's own.
extern "system" fn native_second_key<'local>(
	_env: EnvUnowned<'local>,
	_class: JClass<'local>,
	down: jboolean,
	code: jint,
	source: jint,
	meta: jint,
	typed: jint,
	scan: jint,
	repeat: jboolean,
) {
	tell(News::Key(PanelKey {
		key:    VirtualKey {
			code: Keycode::from(code as u32),
			meta: MetaState(meta as u32),
			typed: char::from_u32(typed as u32).filter(|typed| *typed != '\0'),
			down,
			repeat,
		},
		source: source as u32,
		scan:   u32::try_from(scan).unwrap_or_default(),
	}));
}

/// Called only by StencilActivity.nativeSecondAxes on its UI thread, for each
/// joystick `MotionEvent` of the panel: `SecondScreen.AXES`, in order.
extern "system" fn native_second_axes<'local>(
	mut env: EnvUnowned<'local>,
	_class: JClass<'local>,
	axes: JFloatArray<'local>,
) {
	env.with_env(|env| -> jni::errors::Result<()> {
		let mut at = [0.0; 10];
		axes.get_region(env, 0, &mut at)?;
		let [x, y, z, rz, hat_x, hat_y, left, brake, right, gas] = at;
		tell(News::Axes(Axes {
			left:     Vec2::new(x, y),
			right:    Vec2::new(z, rz),
			hat:      Vec2::new(hat_x, hat_y),
			triggers: [left.max(brake), right.max(gas)],
		}));
		Ok(())
	})
	.resolve::<ThrowRuntimeExAndDefault>();
}

/// Called only by StencilActivity.nativeSecondTouch on its UI thread, once
/// per `MotionEvent` on the panel: `ids`, `tools` and `at` (x, y and
/// pressure each) in pointer order.
extern "system" fn native_second_touch<'local>(
	mut env: EnvUnowned<'local>,
	_class: JClass<'local>,
	millis: jlong,
	action: jint,
	index: jint,
	ids: JIntArray<'local>,
	tools: JIntArray<'local>,
	at: JFloatArray<'local>,
) {
	env.with_env(|env| -> jni::errors::Result<()> {
		let count = ids.len(env)?;
		let mut id = vec![0; count];
		let mut tool = vec![0; count];
		let mut place = vec![0.0; count * 3];
		ids.get_region(env, 0, &mut id)?;
		tools.get_region(env, 0, &mut tool)?;
		at.get_region(env, 0, &mut place)?;
		let contacts = id
			.into_iter()
			.zip(tool)
			.zip(place.as_chunks::<3>().0)
			.map(|((id, tool), &[x, y, pressure])| Contact {
				id,
				tool: ToolType::from(tool as u32),
				x,
				y,
				pressure,
			})
			.collect();
		tell(News::Touches(Touches {
			time: millis as f64 / 1e3,
			action: MotionAction::from(action as u32),
			index: usize::try_from(index).unwrap_or_default(),
			contacts,
		}));
		Ok(())
	})
	.resolve::<ThrowRuntimeExAndDefault>();
}
