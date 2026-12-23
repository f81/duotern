//! [`Driver`]: a document's driver ([`DocWindow`](crate::DocWindow), a
//! headless `stencil-harness` `Session`) as the app's extensions reach it
//! from their hooks ([`Extension::serve`](crate::Extension::serve),
//! [`Extension::command`](crate::Extension::command), …): the document and
//! the app around it, the media features, viewport and timeline the driver
//! feeds the document, its command lines, and documents of the extension's
//! own opened beside it (the devtools window).
//!
//! A driver lends itself for one hook of one extension at a time; the
//! extension sits out of its driver's other calls meanwhile, so the commands
//! it runs through [`Driver::run`] never reach it again.

use serde_json::Value as Json;
use stencil_platform::WindowOptions;
use stencil_thread::Wake;
use stencil_ui::{Document, EventKind, InputEvent, NodeId, gfx};

use crate::{Doc, Extensions, Pane, Synced, perf};

/// A document's driver as an extension reaches it (implemented by the
/// window and the headless session; `stencil-devtools`' agent drives the
/// inspected document through it).
pub trait Driver {
	/// The document.
	fn document(&mut self) -> &mut Document;

	/// The document's window title (`Example`, `Example — review`).
	fn title(&self) -> String;

	/// The driver's clock in ms: a window's app time, a headless session's
	/// virtual time.
	fn now(&self) -> f64;

	/// Handlers on `node`: each one's event kind and whether it runs in the
	/// capture phase ([`stencil_ui::Document::listeners`]).
	fn listeners(&mut self, node: NodeId) -> Vec<(EventKind, bool)>;

	/// Removes `node`'s handlers of `kind`, capture-phase ones too
	/// ([`stencil_ui::Document::off`]).
	fn remove_listeners(&mut self, node: NodeId, kind: EventKind);

	/// Feeds `event` to the document as the user's input (handlers run).
	/// Returns whether a handler took it.
	fn input(&mut self, event: InputEvent) -> bool;

	/// Fires a primary click at `node` ([`stencil_ui::Document::click`]).
	/// Returns whether a handler ran.
	fn click(&mut self, node: NodeId) -> bool;

	/// The app's state as its `state` control command reports it (`null`
	/// when the app reports none, or for a document other than the app's
	/// main one).
	fn state(&mut self) -> Json;

	/// The document's native menus as the `menus` control command reports
	/// them.
	fn menus(&mut self) -> Json;

	/// The document a command line runs on (headless: the `target` one; a
	/// window: its own), with its host (`None` headless), title and the
	/// headless clipboard, as [`Extension::synced`](crate::Extension::synced)
	/// gets them.
	fn synced(&mut self) -> Synced<'_>;

	/// Every document the driver runs (a window: its own; headless: the
	/// main one, then its companions), each as [`Driver::synced`] lends it.
	fn synced_all(&mut self, each: &mut dyn FnMut(Synced<'_>));

	/// The extension's command changed documents (it handed them events):
	/// a headless session frames right after the command, a window asks for
	/// a frame.
	fn changed(&mut self);

	/// Emulates `emulation` for the document: `Some` overrides the system's
	/// value, `None` follows the system again (the driver remembers it).
	fn emulate(&mut self, emulation: &Emulation);

	/// The viewport: its size in CSS px and the device scale.
	fn viewport(&self) -> (gfx::Size, f32);

	/// Resizes the viewport (a window's content; headless, the session's
	/// viewport) to `width` × `height` CSS px, at device `scale` when given
	/// (headless only; windows keep the display's).
	fn set_viewport(&mut self, width: f32, height: f32, scale: Option<f32>);

	/// Drives the document timeline.
	fn timeline(&mut self, timeline: Timeline);

	/// Runs one command line on the document as `ctl` would (a scenario,
	/// control or world command), replying at once.
	///
	/// # Errors
	/// The line does not parse, is not supported or fails, or it retargets
	/// documents or is an extension's own (`target`, `devtools`).
	fn run(&mut self, line: &str) -> Result<Json, String>;

	/// Writes `text` to the clipboard (the headless clipboard in a session).
	fn copy(&mut self, text: &str);

	/// The GPU memory the renderer drawing the document holds, with its
	/// `largest` fragment canvases; `None` when no renderer draws it.
	fn gpu_memory(&mut self, largest: usize) -> Option<GpuMemory>;

	/// How to wake the driver from other threads and documents: it serves
	/// its extensions again ([`Extension::serve`](crate::Extension::serve)).
	fn waker(&self) -> Wake;

	/// Asks for a frame `ms` from now.
	fn request_frame_after(&mut self, ms: f64);

	/// Opens `opening` beside the document: a window of its own (macOS,
	/// Linux, Windows; on Android it fills the device's other screen, and
	/// waits for one it does not have), a companion document headless, which
	/// the `target` command reaches by its name. It closes with the document,
	/// or with [`Driver::close`].
	///
	/// # Errors
	/// The host opens no other window (iOS).
	fn open(&mut self, opening: Opening) -> Result<(), String>;

	/// Brings the document named `name` that [`Driver::open`] opened to the
	/// front: whether one is open.
	fn raise(&mut self, name: &'static str) -> bool;

	/// Closes the document named `name` that [`Driver::open`] opened, if it
	/// is open.
	fn close(&mut self, name: &'static str);
}

/// Media features an extension emulates for a document
/// ([`Driver::emulate`], Playwright's `emulateMedia`; the devtools'
/// Rendering drawer); `None` follows the system.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Emulation {
	/// `prefers-color-scheme: dark` (the system appearance
	/// [`Doc::preferences`](crate::Doc::preferences) gets).
	pub dark: Option<bool>,
	/// `prefers-reduced-motion: reduce`.
	pub reduce_motion: Option<bool>,
	/// `prefers-reduced-transparency: reduce`; available with
	/// `reduce-transparency`.
	#[cfg(feature = "reduce-transparency")]
	pub reduce_transparency: Option<bool>,
	/// `prefers-contrast: more`.
	pub increase_contrast: Option<bool>,
	/// The system's Differentiate Without Color.
	pub differentiate_without_color: Option<bool>,
	/// The window has key focus (`:focus-visible`, inactive styling).
	pub focused: Option<bool>,
}

/// How an extension drives a document's timeline ([`Driver::timeline`];
/// the devtools' Animations drawer).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Timeline {
	/// Runs at `rate` × real time (1 normal, 0.25 and 0.1 slow motion).
	Run {
		/// Speed relative to real time.
		rate: f64,
	},
	/// Stops (`freeze-anims`): document time stands still, timers wait.
	Freeze,
	/// Stops and puts every running animation `ms` into its run
	/// (`motion-at`).
	MotionAt(f64),
}

/// What [`Driver::gpu_memory`] reports.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuMemory {
	/// The renderer's own count, by what holds it
	/// ([`gfx::Renderer::memory`]).
	pub renderer: gfx::Memory,
	/// What the device holds for the whole process, driver padding and
	/// drawables included ([`gfx::Gpu::allocated`]); `None` off Metal.
	pub device:   Option<u64>,
}

/// A drawn frame of a document as its driver hands it to the extensions
/// ([`Extension::frame`](crate::Extension::frame); the devtools'
/// Performance panel).
#[derive(Clone, Copy, Debug)]
pub struct FrameTiming<'a> {
	/// The frame's timing by phase.
	pub sample: &'a perf::Sample,
	/// The GPU time that came in with it (ms), where the device times.
	pub gpu:    Option<f64>,
	/// Input events since the previous frame.
	pub events: u32,
	/// Wakes since the previous frame.
	pub wakes:  u32,
	/// When it was drawn, on the driver's clock ([`Driver::now`]).
	pub at:     f64,
}

/// A document an extension opens beside the one it extends, with its own
/// extensions ([`Driver::open`]; the devtools window).
pub struct Opening {
	/// Its `target` name.
	pub(crate) name:    &'static str,
	/// Its window.
	pub(crate) options: WindowOptions,
	/// The document and its extensions.
	pub(crate) doc:     Box<dyn Open>,
}

impl Opening {
	/// `doc` named `name`, in a window opened with `options`, running
	/// `extensions` around it.
	pub fn new<D: Doc>(
		name: &'static str,
		options: WindowOptions,
		doc: D,
		extensions: Extensions<D>,
	) -> Self {
		Self { name, options, doc: Box::new(Opened { doc, extensions }) }
	}

	/// Its `target` name.
	pub const fn name(&self) -> &'static str {
		self.name
	}

	/// Its name, window options and document, as a headless driver runs it
	/// beside the one it extends (its extensions stay behind: a session runs
	/// the app's around every document).
	pub fn into_pane(self) -> (&'static str, WindowOptions, Box<dyn Pane>) {
		(self.name, self.options, self.doc.pane())
	}
}

/// A document of any type that a driver opens ([`Opening`]).
pub trait Open {
	/// Opens it in a window of its own named `name`.
	#[cfg(any(target_os = "macos", target_os = "linux", windows, target_os = "android"))]
	fn window(
		self: Box<Self>,
		host: &mut stencil_platform::Host,
		options: &WindowOptions,
		name: &'static str,
	) -> stencil_platform::Window;

	/// It as a headless companion document (its extensions stay behind: a
	/// session runs the app's around every document).
	fn pane(self: Box<Self>) -> Box<dyn Pane>;
}

/// [`Opening`]'s document and extensions.
struct Opened<D: Doc> {
	/// The document.
	doc:        D,
	/// Its extensions.
	#[cfg_attr(
		target_os = "ios",
		expect(dead_code, reason = "iOS opens no documents in windows, which take them")
	)]
	extensions: Extensions<D>,
}

impl<D: Doc> Open for Opened<D> {
	#[cfg(any(target_os = "macos", target_os = "linux", windows, target_os = "android"))]
	fn window(
		self: Box<Self>,
		host: &mut stencil_platform::Host,
		options: &WindowOptions,
		name: &'static str,
	) -> stencil_platform::Window {
		crate::open(host, self.doc, self.extensions, options, name)
	}

	fn pane(self: Box<Self>) -> Box<dyn Pane> {
		Box::new(self.doc)
	}
}
