//! A [`DocWindow`]'s side of its extensions' driver hooks
//! ([`Extension::key`], [`Extension::serve`], [`Extension::intercept`],
//! [`Extension::intercept_chrome`], [`Extension::frame`],
//! [`Extension::command`]). It lends itself to each as its [`Driver`]
//! ([`WindowDriver`]), the extension sitting out of the window's other calls
//! meanwhile.

use serde_json::Value as Json;
use stencil_platform::{Event, Host, Size};
use stencil_thread::Wake;
use stencil_ui::{Document, EventKind, InputEvent, NodeId};

use crate::{
	Doc, DocWindow, Driver, Emulation, Extension, FrameTiming, GpuMemory, Lent, Opening, Synced,
	Timeline, grammar::Token, menus::no_menus_json, perf,
};

impl<D: Doc> DocWindow<D> {
	/// Lends the window to `hook` of each extension in turn, until one
	/// returns `true` (when `first`) or through all of them: whether any
	/// returned `true`.
	fn lend(
		&mut self,
		host: &mut Host,
		first: bool,
		mut hook: impl FnMut(&mut dyn Extension<D>, &mut dyn Driver) -> bool,
	) -> bool {
		let mut any = false;
		for i in 0..self.extensions.len() {
			let mut extension = self.extensions.take(i);
			any |= hook(&mut *extension, &mut WindowDriver::new(self, host));
			self.extensions.put(i, extension);
			if any && first {
				break;
			}
		}
		any
	}

	/// Shows a raw key `event` to the extensions before the document
	/// ([`Extension::key`]): whether one took it.
	pub(crate) fn key_extensions(&mut self, host: &mut Host, event: &Event) -> bool {
		self.lend(host, true, |extension, driver| extension.key(driver, event))
	}

	/// Serves the extensions after the document's update and on every wake
	/// ([`Extension::serve`]): whether one changed the document (the frame
	/// then updates it again before painting).
	pub(crate) fn serve_extensions(&mut self, host: &mut Host) -> bool {
		self.lend(host, false, |extension, driver| extension.serve(driver))
	}

	/// Shows a press claimed by native window chrome to the extensions
	/// ([`Extension::intercept_chrome`]): whether one took it instead.
	pub(crate) fn intercept_chrome_extensions(
		&mut self,
		host: &mut Host,
		event: &InputEvent,
	) -> bool {
		let taken =
			self.lend(host, true, |extension, driver| extension.intercept_chrome(driver, event));
		if taken {
			host.request_frame();
		}
		taken
	}

	/// Shows `event`, about to reach the document, to the extensions first
	/// ([`Extension::intercept`]): whether one took it.
	pub(crate) fn intercept_extensions(&mut self, host: &mut Host, event: &InputEvent) -> bool {
		let taken = self.lend(host, true, |extension, driver| extension.intercept(driver, event));
		if taken {
			host.request_frame();
		}
		taken
	}

	/// Hands a drawn frame's timing to the extensions
	/// ([`Extension::frame`]).
	pub(crate) fn frame_extensions(&mut self, sample: &perf::Sample, gpu: Option<f64>) {
		if self.extensions.is_empty() {
			return;
		}
		let (events, wakes) = self.perf.pending();
		let timing = FrameTiming { sample, gpu, events, wakes, at: self.now };
		self.extensions.frame(&timing);
	}

	/// Runs `line` (its `words`), a command of extension `set`'s
	/// ([`Extension::command`]).
	pub(crate) fn command_extension(
		&mut self,
		host: &mut Host,
		set: &str,
		line: &str,
		words: &[Token],
	) -> Result<Option<Json>, String> {
		let Some(i) = self.extensions.find(set) else {
			return Err(stencil_i18n::tr!("control.no_extension", set = set));
		};
		let mut extension = self.extensions.take(i);
		let result = extension.command(&mut WindowDriver::new(self, host), line, words);
		self.extensions.put(i, extension);
		result
	}

	/// Whether the last command of extension `set` replies later
	/// ([`Extension::awaits`]).
	pub(crate) fn extension_awaits(&self, set: &str) -> bool {
		self
			.extensions
			.find(set)
			.is_some_and(|i| self.extensions.awaits(i))
	}

	/// The reply extension `set`'s command left for later, once ready
	/// ([`Extension::reply`]).
	pub(crate) fn reply_extension(
		&mut self,
		host: &mut Host,
		set: &str,
	) -> Option<Result<Option<Json>, String>> {
		let i = self.extensions.find(set)?;
		let mut extension = self.extensions.take(i);
		let reply = extension.reply(&mut WindowDriver::new(self, host));
		self.extensions.put(i, extension);
		reply
	}
}

/// A [`DocWindow`]'s document and the app around it as an extension's hook
/// reaches them.
pub struct WindowDriver<'a, D: Doc> {
	/// The window (the extension taken out while this lives).
	window:   &'a mut DocWindow<D>,
	/// Its host.
	host:     &'a mut Host,
	/// The viewport when this was made: size (CSS px), scale.
	viewport: (Size, f32),
}

impl<'a, D: Doc> WindowDriver<'a, D> {
	/// Lends `window` and its `host`.
	pub(crate) fn new(window: &'a mut DocWindow<D>, host: &'a mut Host) -> Self {
		let ui = window.doc.ui();
		let viewport = (ui.viewport, ui.scale);
		Self { window, host, viewport }
	}
}

impl<D: Doc> Driver for WindowDriver<'_, D> {
	fn document(&mut self) -> &mut Document {
		self.window.doc.ui()
	}

	fn title(&self) -> String {
		self.window.title.clone()
	}

	fn now(&self) -> f64 {
		self.window.now
	}

	fn listeners(&mut self, node: NodeId) -> Vec<(EventKind, bool)> {
		self.window.doc.ui().listeners(node)
	}

	fn remove_listeners(&mut self, node: NodeId, kind: EventKind) {
		self.window.doc.ui().off(node, kind);
	}

	fn input(&mut self, event: InputEvent) -> bool {
		self.host.request_frame();
		self.window.dispatch(event)
	}

	fn click(&mut self, node: NodeId) -> bool {
		self.changed();
		self.window.doc.ui().click(node)
	}

	fn state(&mut self) -> Json {
		self.window.app_state()
	}

	fn menus(&mut self) -> Json {
		self
			.window
			.doc
			.menus()
			.map_or_else(no_menus_json, |menus| menus.json())
	}

	fn synced(&mut self) -> Synced<'_> {
		Synced {
			host:      Some(&mut *self.host),
			doc:       Lent::new(&mut *self.window.doc),
			title:     &mut self.window.title,
			clipboard: None,
		}
	}

	fn synced_all(&mut self, each: &mut dyn FnMut(Synced<'_>)) {
		each(self.synced());
	}

	fn changed(&mut self) {
		self.window.frame_state.invalidate();
		self.host.request_frame();
	}

	fn emulate(&mut self, emulation: &Emulation) {
		let was = std::mem::replace(&mut self.window.emulated, *emulation);
		self.window.sync_media();
		if was.focused != emulation.focused {
			let focused = emulation.focused.unwrap_or(self.window.settings.focused);
			self.window.doc.window_focus(focused);
			self.window.dispatch(InputEvent::WindowFocus(focused));
		}
		self.host.request_frame();
	}

	fn viewport(&self) -> (Size, f32) {
		self.viewport
	}

	fn set_viewport(&mut self, width: f32, height: f32, _scale: Option<f32>) {
		let size = Size::new(width, height);
		self.viewport.0 = size;
		self.host.set_content_size(size);
	}

	fn timeline(&mut self, timeline: Timeline) {
		let window = &mut *self.window;
		let now = window.now;
		match timeline {
			Timeline::Run { rate } => {
				window.timeline.thaw(now);
				window.timeline.set_rate(now, rate);
			},
			Timeline::Freeze => window.timeline.freeze(now),
			Timeline::MotionAt(ms) => {
				window.timeline.freeze(now);
				window.doc.ui().seek_animations(ms);
			},
		}
		self.host.request_frame();
	}

	fn run(&mut self, line: &str) -> Result<Json, String> {
		self.window.run_for_extension(self.host, line)
	}

	fn copy(&mut self, text: &str) {
		self.host.set_clipboard_text(text);
	}

	fn gpu_memory(&mut self, largest: usize) -> Option<GpuMemory> {
		Some(GpuMemory {
			renderer: self.window.renderer.memory(largest),
			device:   self.window.gpu.allocated(),
		})
	}

	fn waker(&self) -> Wake {
		let proxy = self.host.proxy();
		Wake::new(move || proxy.wake())
	}

	fn request_frame_after(&mut self, ms: f64) {
		self.host.request_frame_after(ms.max(0.0) / 1000.0);
	}

	#[cfg(any(target_os = "macos", target_os = "linux", windows, target_os = "android"))]
	fn open(&mut self, opening: Opening) -> Result<(), String> {
		let window = opening
			.doc
			.window(self.host, &opening.options, opening.name);
		self.window.opened.push((opening.name, window));
		self.host.request_frame();
		Ok(())
	}

	#[cfg(target_os = "ios")]
	fn open(&mut self, _opening: Opening) -> Result<(), String> {
		Err(stencil_i18n::tr!("control.no_other_window").into_owned())
	}

	#[cfg(any(target_os = "macos", target_os = "linux", windows, target_os = "android"))]
	fn raise(&mut self, name: &'static str) -> bool {
		let opened = self.window.opened.iter().find(|(n, _)| *n == name);
		if let Some((_, window)) = opened {
			window.show(true);
		}
		opened.is_some()
	}

	#[cfg(target_os = "ios")]
	fn raise(&mut self, _name: &'static str) -> bool {
		false
	}

	fn close(&mut self, name: &'static str) {
		// Dropping a window closes it.
		#[cfg(any(target_os = "macos", target_os = "linux", windows, target_os = "android"))]
		self.window.opened.retain(|(n, _)| *n != name);
		#[cfg(target_os = "ios")]
		let _ = name;
		self.host.request_frame();
	}
}
