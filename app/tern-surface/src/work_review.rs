//! A read-only review of the patches in one work fold: every file's diff in
//! one scroll, under a file list that slides over it for an overview and to
//! jump by. The frame follows the git review glimpse; both read only the
//! captured turn.
//!
//! The review of a whole chat ([`fill`]) has no frame: the diff alone fills
//! the pane, a header sticking to the top of each file, and a caller scrolls
//! it ([`Review::seek`]).

mod inspector;
mod patch;

use stencil_i18n::tr;
use stencil_ui::{Document, Event, EventKind, Key, NodeId, Tag};
use tern_icons::Icon;

use self::{
	inspector::{Inspector, Pick},
	patch::{Act, PatchPane},
};
use crate::{
	kinds::chips,
	review::InView,
	view::{Cx, Output, State},
	work_changes::Changes,
};

/// The diff and its file list share a current file, independent of the
/// working tree.
pub struct Review {
	changes: Changes,
	/// The counter that opened a framed review.
	anchor:  Option<NodeId>,
	restore: Option<NodeId>,
	/// The review; `files-open` while the file list stays open.
	root:    NodeId,
	/// The header's buttons and the file list, which a review filling the
	/// pane has none of.
	frame:   Option<Frame>,
	patch:   PatchPane,
}

/// What a framed review has besides its diff.
struct Frame {
	/// Opens and closes the file list.
	files:     NodeId,
	zoom:      NodeId,
	close:     NodeId,
	inspector: Inspector,
	/// The file the list shows as current.
	selected:  Option<usize>,
}

/// A review asked for, opened with the next sync.
pub enum Request {
	/// The changes of the run of work at this fold key, from its counter.
	Fold(String),
	/// The changes of a whole chat, filling the pane.
	Chat(Changes),
}

/// Opens the read-only review of one fold's changes, giving the keyboard to
/// its diff.
pub fn open(cx: &mut Cx<'_>, changes: Changes, anchor: NodeId) {
	close(cx.st, cx.ui);
	mount(cx, changes, Some(anchor));
}

/// Opens the review of a whole chat's changes as the diff alone, filling the
/// pane. One already open this way is replaced, the view kept in the same file
/// at the same share when the file is still among the changes.
pub fn fill(cx: &mut Cx<'_>, changes: Changes) {
	let kept = cx
		.st
		.chrome
		.work_review
		.as_ref()
		.filter(|r| r.fills())
		.and_then(|r| {
			let seen = r.patch.in_view(cx.ui)?;
			Some((r.changes.files[seen.file].path.clone(), seen.from))
		});
	close(cx.st, cx.ui);
	mount(cx, changes, None);
	if let Some((path, at)) = kept
		&& let Some(review) = cx.st.chrome.work_review.as_mut()
		&& let Some(file) = review.changes.files.iter().position(|f| f.path == path)
	{
		review.patch.seek(cx.ui, file, at);
	}
}

/// Mounts the review of `changes`: framed when opened from the counter
/// `anchor`, else the diff alone.
fn mount(cx: &mut Cx<'_>, changes: Changes, anchor: Option<NodeId>) {
	// The diff's files run in the order the list shows them.
	let changes = changes.folders_first();
	let ui = &mut *cx.ui;
	let restore = ui.focused();
	let root = el(ui, cx.st.regions[2], Tag::Div, "sf-work-review");
	ui.add_class(root, "sf-deco");
	let (patch, frame) = if anchor.is_some() {
		let card = el(ui, root, Tag::Div, "sf-wr-card");
		ui.set_attr(card, "tabindex", "-1");
		ui.set_attr(card, "role", "dialog");
		ui.set_attr(card, "aria-modal", "true");
		ui.set_attr(card, "aria-label", tr!("work_review.title"));
		// Tab and ⇧Tab cycle inside the card.
		ui.set_focus_boundary(card, true);
		let head = el(ui, card, Tag::Div, "sf-wr-head");
		chips::append_icon(ui, head, Icon::Diff);
		let heading = el(ui, head, Tag::Span, "sf-wr-title");
		ui.append_text(heading, &tr!("work_inspector.source"));
		// The directory the paths read relative to.
		let place = cx.env.place;
		if !place.label.is_empty() {
			let at = el(ui, head, Tag::Span, "sf-wr-place");
			ui.append_text(at, place.label);
			ui.set_attr(at, "title", place.path.to_owned());
		}
		let workspace = el(ui, card, Tag::Div, "gb");
		ui.add_class(workspace, "review");
		ui.add_class(workspace, "insp-open");
		let body = el(ui, workspace, Tag::Div, "gb-main");
		ui.add_class(body, "sf-wr-body");
		let left = el(ui, body, Tag::Div, "gb-center");
		ui.add_class(left, "sf-wr-patch");
		let patch = PatchPane::new(ui, Some(head), left, &changes);
		let files = control(ui, head, "sf-wr-files", Icon::DockRight, &tr!("forms_phone.files"));
		ui.set_attr(files, "aria-expanded", "false");
		let zoom = control(ui, head, "sf-wr-zoom", Icon::Expand, &tr!("tape.zoom"));
		ui.set_attr(zoom, "aria-pressed", "false");
		let done = control(ui, head, "sf-wr-close", Icon::X, &tr!("picker_render.close_esc"));
		// The file list's lip: the pointer resting on it slides the list in.
		el(ui, body, Tag::Div, "sf-wr-lip");
		let side = el(ui, body, Tag::Div, "gb-inspector");
		ui.add_class(side, "sf-wr-side");
		let inspector = Inspector::new(cx, side, &changes);
		(patch, Some(Frame { files, zoom, close: done, inspector, selected: None }))
	} else {
		ui.add_class(root, "fill");
		let patch = el(ui, root, Tag::Div, "sf-wr-patch");
		(PatchPane::new(ui, None, patch, &changes), None)
	};
	let mut review = Review { changes, anchor, restore, root, frame, patch };
	review.follow(cx.ui);
	cx.ui.focus(match &review.frame {
		Some(frame) if review.changes.files.is_empty() => frame.close,
		_ => review.patch.viewport,
	});
	cx.st.chrome.work_review = Some(review);
	cx.st.out.push(Output::Paged);
	cx.on(root, EventKind::Click, |st, ui, ev| {
		ev.stop();
		let Some(review) = st.chrome.work_review.as_mut() else {
			return;
		};
		let on = |ui: &Document, node: NodeId| ui.inclusive_ancestors(ev.target).any(|n| n == node);
		if let Some(&Frame { files, zoom, close: done, .. }) = review.frame.as_ref() {
			if ev.target == review.root || on(ui, done) {
				close(st, ui);
				return;
			}
			if on(ui, files) {
				let open = !review.files_open(ui);
				review.show_files(ui, open);
				st.dirty = true;
				return;
			}
			if on(ui, zoom) {
				let zoomed = !ui.has_class(review.root, "zoomed");
				ui.toggle_class(review.root, "zoomed", zoomed);
				ui.set_attr(zoom, "aria-pressed", if zoomed { "true" } else { "false" });
				chips::set_icon(ui, zoom, Some(if zoomed { Icon::Shrink } else { Icon::Expand }));
				st.dirty = true;
				return;
			}
		}
		let pick = review
			.frame
			.as_mut()
			.and_then(|f| f.inspector.click(ui, &review.changes, ev.target));
		if let Some(pick) = pick {
			match pick {
				// The list stays while the pointer rests on it.
				Pick::File(file) => review.visit(ui, file),
				Pick::Mark(file) => {
					review.mark(ui, file);
				},
			}
		} else {
			if on(ui, review.patch.viewport) {
				review.show_files(ui, false);
			}
			if let Act::Mark(file) = review.patch.click(ui, ev.target) {
				review.mark(ui, file);
			}
		}
		st.dirty = true;
	});
	cx.on(root, EventKind::PointerDown, move |_st, _ui, ev| {
		ev.stop();
		if ev.target == root {
			ev.keep_focus();
		}
	});
	cx.on(root, EventKind::PointerUp, |_st, _ui, ev| ev.stop());
	cx.on(root, EventKind::Wheel, |st, ui, ev| {
		ev.stop();
		if let Some(r) = &st.chrome.work_review
			&& !ui.inclusive_ancestors(ev.target).any(|n| {
				n == r.patch.viewport || r.frame.as_ref().is_some_and(|f| n == f.inspector.list)
			}) {
			ev.prevent();
		}
	});
	cx.on(root, EventKind::KeyDown, keydown);
	cx.on(root, EventKind::KeyUp, |_, _, ev| ev.stop());
}

fn el(ui: &mut Document, parent: NodeId, tag: Tag, class: &str) -> NodeId {
	let e = ui.create(tag);
	ui.add_class(e, class);
	ui.append(parent, e);
	e
}

fn control(ui: &mut Document, head: NodeId, class: &str, icon: Icon, label: &str) -> NodeId {
	let button = el(ui, head, Tag::Button, class);
	ui.set_attr(button, "aria-label", label.to_owned());
	ui.set_attr(button, "title", label.to_owned());
	chips::append_icon(ui, button, icon);
	button
}

impl Review {
	/// Keeps fit and headless captures waiting only while the files near the
	/// view are coloring.
	pub(crate) fn highlight_pending(&self) -> bool {
		self.patch.highlight_pending()
	}

	/// Whether a jump waits to land, the diff scrolled or its colors are
	/// arriving since the last [`fit`].
	pub(crate) fn fit_due(&self, ui: &Document) -> bool {
		self.patch.fit_due(ui) || self.highlight_pending()
	}

	/// Whether the diff fills the pane alone.
	pub(crate) const fn fills(&self) -> bool {
		self.frame.is_none()
	}

	/// Places the diff by a file's share of lines ([`PatchPane::seek`]).
	pub(crate) fn seek(&mut self, ui: &mut Document, file: usize, at: f32) {
		self.patch.seek(ui, file, at);
		self.follow(ui);
	}

	/// What the diff shows ([`PatchPane::in_view`]).
	pub(crate) fn in_view(&self, ui: &Document) -> Option<InView> {
		self.patch.in_view(ui)
	}

	/// Shows the diff's current file as the list's.
	fn follow(&mut self, ui: &mut Document) {
		let file = self.patch.file();
		if let Some(at) = file
			&& let Some(frame) = &mut self.frame
			&& frame.selected != file
		{
			frame.selected = file;
			frame.inspector.select(ui, &self.changes, at);
		}
	}

	/// Brings file `file` to the top of the diff.
	fn jump(&mut self, ui: &mut Document, file: usize) {
		self.patch.jump(ui, file);
		self.follow(ui);
	}

	/// Goes to read file `file`: unfolded, the keyboard in the diff.
	fn visit(&mut self, ui: &mut Document, file: usize) {
		self.patch.fold(ui, file, false);
		self.jump(ui, file);
		self.show_files(ui, false);
	}

	/// Toggles file `file`'s reviewed mark, folding it once reviewed; whether
	/// it is now.
	fn mark(&mut self, ui: &mut Document, file: usize) -> bool {
		let Some(frame) = &mut self.frame else {
			return false;
		};
		let reviewed = frame.inspector.toggle_reviewed(ui, file);
		self.patch.mark(ui, file, reviewed);
		self.follow(ui);
		reviewed
	}

	fn files_open(&self, ui: &Document) -> bool {
		ui.has_class(self.root, "files-open")
	}

	/// Slides the file list over the diff, or lets it go back past the edge;
	/// the keyboard goes along. Closed, it still peeks while the pointer or
	/// the keyboard is in it.
	fn show_files(&self, ui: &mut Document, open: bool) {
		let Some(frame) = &self.frame else {
			return;
		};
		ui.toggle_class(self.root, "files-open", open);
		ui.set_attr(frame.files, "aria-expanded", if open { "true" } else { "false" });
		ui.focus(if open {
			frame.inspector.list
		} else {
			self.patch.viewport
		});
	}

	/// Handles key `key` pressed in the file list.
	fn list_key(&mut self, ui: &mut Document, key: Key) {
		let Some(frame) = &mut self.frame else {
			return;
		};
		if key == Key::Enter
			&& let Some(file) = frame.inspector.cursor_file()
		{
			self.visit(ui, file);
			return;
		}
		match frame.inspector.key(ui, &self.changes, &key) {
			Some(Pick::File(file)) => self.jump(ui, file),
			Some(Pick::Mark(file)) => {
				self.mark(ui, file);
			},
			None => {},
		}
	}
}

fn keydown(st: &mut State, ui: &mut Document, ev: &mut Event) {
	ev.stop();
	let Some(press) = ev.key_press() else { return };
	let Some(review) = st.chrome.work_review.as_mut() else {
		return;
	};
	if press.mods.primary && press.latin_key() == Key::Char('c') {
		return;
	}
	let focused = ui.focused();
	let in_list = review
		.frame
		.as_ref()
		.is_some_and(|f| focused == Some(f.inspector.list));
	let plain = !press.mods.primary && !press.mods.secondary && !press.mods.alt;
	// Native buttons click on Enter and on Space release. Stop propagation,
	// not the default activation; the Click handler performs the action.
	if plain
		&& matches!(press.key, Key::Enter | Key::Space)
		&& focused.is_some_and(|n| ui.node(n).tag() == Some(Tag::Button))
	{
		return;
	}
	ev.prevent();
	if !plain {
		if !press.mods.shift
			&& matches!(press.key, Key::Up | Key::Down)
			&& (press.mods.alt || press.mods.secondary || press.mods.primary)
		{
			review
				.patch
				.step(ui, if press.key == Key::Up { -1 } else { 1 });
			st.dirty = true;
		}
		return;
	}
	if press.key == Key::Escape {
		// The file list goes back behind the edge first.
		if in_list || review.files_open(ui) {
			review.show_files(ui, false);
			st.dirty = true;
		} else {
			close(st, ui);
		}
		return;
	}
	if let Some(i) = review.patch.file()
		&& matches!(press.key, Key::Char('[' | ']'))
	{
		let next = if press.key == Key::Char('[') {
			i.saturating_sub(1)
		} else {
			(i + 1).min(review.changes.files.len() - 1)
		};
		review.jump(ui, next);
	} else if in_list {
		review.list_key(ui, press.key);
	} else if focused.is_some_and(|f| {
		ui.inclusive_ancestors(f)
			.any(|n| n == review.patch.viewport)
	}) {
		match press.key {
			Key::Right => {
				if let Some(frame) = &review.frame {
					ui.focus(frame.inspector.list);
				}
			},
			Key::Enter => review.patch.toggle_current(ui),
			// Reviewed, on to the next file that isn't.
			Key::Char('v' | 'V') => {
				if let Some(file) = review.patch.file()
					&& review.mark(ui, file)
					&& let Some(next) = review
						.frame
						.as_ref()
						.and_then(|f| f.inspector.unread_from(file))
				{
					review.jump(ui, next);
				}
			},
			_ => review.patch.key(ui, &press.key, press.mods.shift, st.line),
		}
	}
	st.dirty = true;
}

/// Sizes to the review frame and materializes the scroll windows of the diff
/// and the file list.
pub fn fit(cx: &mut Cx<'_>) -> bool {
	let Some(mut review) = cx.st.chrome.work_review.take() else {
		return false;
	};
	let before = cx.ui.generation();
	let width = cx.st.css(cx.ui.client_size(review.root).w);
	cx.ui.toggle_class(review.root, "narrow", width < 600.0);
	cx.ui.toggle_class(review.root, "touch", cx.env.phone);
	let moved = review.patch.fit(cx, &review.changes);
	review.follow(cx.ui);
	if let Some(frame) = &mut review.frame {
		frame.inspector.fit(cx.ui, &review.changes, cx.env.phone);
	}
	cx.st.chrome.work_review = Some(review);
	moved || cx.ui.generation() != before
}

/// Removes the review and restores focus to its invoking counter, or its
/// previous focus if virtualization has taken the counter out of the DOM.
pub fn close(st: &mut State, ui: &mut Document) -> bool {
	let Some(review) = st.chrome.work_review.take() else {
		return false;
	};
	let restore = ui
		.focused()
		.is_none_or(|f| ui.inclusive_ancestors(f).any(|n| n == review.root));
	ui.remove(review.root);
	if restore
		&& let Some(to) = [review.anchor, review.restore]
			.into_iter()
			.flatten()
			.find(|&n| ui.contains(n) && ui.is_attached(n))
	{
		ui.focus(to);
	}
	st.out.push(Output::Paged);
	st.dirty = true;
	true
}
