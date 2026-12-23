//! The review's diff: every recorded file under a header of its own, in one
//! scroll. The only source supplied to the renderer is the files' captured
//! lines; even the syntax grammar is picked by name.
//!
//! A file's rows are built as the scroll nears it; until then its section
//! stands in at its line count. The *current* file is the one whose header
//! sticks to the top. A jump makes its target current at once and keeps it so
//! while the sections around it settle, until the user scrolls
//! ([`Follow`]).
//!
//! Without a header bar to carry its layout and change controls the pane
//! only scrolls: its files have no reviewed marks and its layout stays
//! unified. A caller then places the view by a file's share of lines
//! ([`PatchPane::seek`]) and reads it the same way ([`PatchPane::in_view`]).

use stencil_i18n::tr;
use stencil_ui::{Document, Key, NodeId, ScrollBehavior, Tag};
use tern_icons::Icon;

use super::{control, el};
use crate::{
	kinds::{chips, diff::RecordedDiff},
	review::{InView, TEXT_LINES},
	view::Cx,
	work_changes::{ChangedFile, Changes},
};

/// How far (px) a landed jump may sit from its target: layout rounding.
const LANDED: f32 = 1.0;

/// A recorded change: `hunk` of file `file`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Spot {
	file: usize,
	hunk: usize,
}

/// Which of the scroll offset and the current spot leads the other.
#[derive(Clone, Copy)]
enum Follow {
	/// The spot is whatever the top of the view shows.
	Scroll,
	/// A jump to the spot lands with the next fit.
	Due,
	/// A jump landed, the spot staying current until the user scrolls: the
	/// last files may be too short to reach the top.
	Held,
}

/// A place in a file named by how far through its lines it is.
#[derive(Clone, Copy)]
struct Aim {
	file: usize,
	/// 0..=1.
	at:   f32,
}

/// The layout and change controls a header bar carries for the diff.
struct Controls {
	layout:   [NodeId; 2],
	nav:      [NodeId; 2],
	position: NodeId,
}

/// What a click in the diff asks of the review.
pub(super) enum Act {
	/// Toggle file `.0`'s reviewed mark.
	Mark(usize),
	/// Handled here, or nothing to do.
	Done,
}

/// One file's section.
struct Part {
	/// The section: `on` while its file is current, `shut` while folded.
	root:   NodeId,
	head:   NodeId,
	fold:   NodeId,
	/// The reviewed mark, when the review keeps them.
	mark:   Option<NodeId>,
	body:   NodeId,
	/// The file's recorded changes.
	hunks:  usize,
	/// How many changes the files before it hold.
	before: usize,
	folded: bool,
	/// Its rows, from when the scroll first nears it.
	diff:   Option<RecordedDiff>,
}

impl Part {
	fn new(
		ui: &mut Document,
		parent: NodeId,
		file: &ChangedFile,
		before: usize,
		marked: bool,
	) -> Self {
		let root = el(ui, parent, Tag::Div, "sf-wr-part");
		ui.set_attr(root, "role", "region");
		ui.set_attr(root, "aria-label", file.path.clone());
		let head = el(ui, root, Tag::Div, "sf-wr-fh");
		let fold = el(ui, head, Tag::Button, "sf-wr-fold");
		ui.set_attr(fold, "aria-label", file.path.clone());
		ui.set_attr(fold, "aria-expanded", "true");
		ui.set_attr(fold, "tabindex", "-1");
		chips::append_icon(ui, fold, Icon::Chev);
		let (class, letter) = file.change.badge();
		let badge = el(ui, head, Tag::Span, "ki-st");
		ui.add_class(badge, class);
		ui.append_text(badge, letter);
		let path = el(ui, head, Tag::Div, "sf-wr-path");
		let start = file.path.rfind(['/', '\\']).map_or(0, |i| i + 1);
		let (dir, name) = file.path.split_at(start);
		for (class, text) in [("dir", dir), ("nm", name)] {
			let span = el(ui, path, Tag::Span, class);
			ui.append_text(span, text);
		}
		let stat = el(ui, head, Tag::Span, "ki-stat");
		for (class, text) in [("a", format!("+{}", file.added)), ("d", format!("−{}", file.removed))]
		{
			let span = el(ui, stat, Tag::Span, class);
			ui.append_text(span, &text);
		}
		let mark = marked.then(|| {
			let mark = el(ui, head, Tag::Button, "gr-rv");
			ui.set_attr(mark, "aria-label", tr!("work_inspector.reviewed"));
			ui.set_attr(mark, "title", tr!("work_inspector.reviewed_v"));
			ui.set_attr(mark, "aria-pressed", "false");
			ui.set_attr(mark, "tabindex", "-1");
			chips::append_icon(ui, mark, Icon::Check);
			mark
		});
		let body = el(ui, root, Tag::Div, "sf-wr-pb");
		let recorded = || file.hunks.iter().filter(|h| !h.lines.is_empty());
		let hunks = recorded().count();
		if hunks == 0 {
			ui.add_class(body, "drawn");
			let empty = el(ui, body, Tag::Div, "sf-wr-empty");
			ui.append_text(empty, &tr!("work_review.no_patch"));
		} else {
			// A row per line and per change's header.
			let rows = hunks + recorded().map(|h| h.lines.len()).sum::<usize>();
			ui.style(body).var("--wr-rows", rows);
		}
		Self { root, head, fold, mark, body, hunks, before, folded: false, diff: None }
	}

	/// Whether stepping through changes stops here.
	fn steps(&self) -> bool {
		self.hunks > 0 && !self.folded
	}
}

pub(super) struct PatchPane {
	pub(super) viewport: NodeId,
	surface:             NodeId,
	controls:            Option<Controls>,
	parts:               Vec<Part>,
	/// The recorded changes of every file.
	total:               usize,
	current:             Spot,
	follow:              Follow,
	/// Where a seek put the view, while a jump to it lands or holds
	/// ([`Follow`]): the rows around it settle to their heights, which move
	/// it.
	aim:                 Option<Aim>,
	/// The scroll offset the last fit left.
	fitted:              f32,
	split:               bool,
}

fn button(ui: &mut Document, parent: NodeId, class: &str, icon: Icon, label: &str) -> NodeId {
	let b = control(ui, parent, class, icon, label);
	ui.add_class(b, "icon-btn");
	b
}

fn available(ui: &mut Document, node: NodeId, on: bool) {
	if on {
		ui.remove_attr(node, "disabled");
		ui.remove_attr(node, "tabindex");
	} else {
		ui.set_attr(node, "disabled", "");
		ui.set_attr(node, "tabindex", "-1");
	}
}

impl PatchPane {
	/// Mounts the sections of `changes` into `parent` and, given the review's
	/// header `bar`, their layout and change controls into it; without one the
	/// files keep no reviewed marks.
	pub(super) fn new(
		ui: &mut Document,
		bar: Option<NodeId>,
		parent: NodeId,
		changes: &Changes,
	) -> Self {
		let controls = bar.map(|bar| {
			let layouts = el(ui, bar, Tag::Div, "kd-grp");
			ui.add_class(layouts, "sf-wr-layout");
			let layout = [
				button(ui, layouts, "kd-lay-u", Icon::Unified, &tr!("work_review_patch.unified")),
				button(ui, layouts, "kd-lay-s", Icon::Split, &tr!("work_review_patch.split")),
			];
			let jumps = el(ui, bar, Tag::Div, "kd-grp");
			let prev = button(
				ui,
				jumps,
				"sf-wr-prev",
				Icon::ChevUp,
				&tr!("work_review_patch.previous_change"),
			);
			let position = el(ui, jumps, Tag::Span, "kd-hn");
			ui.set_attr(position, "title", tr!("work_review_patch.current_change"));
			let next =
				button(ui, jumps, "sf-wr-next", Icon::Chev, &tr!("work_review_patch.next_change"));
			Controls { layout, nav: [prev, next], position }
		});

		let surface = el(ui, parent, Tag::Div, "sf-wr-surface");
		let viewport = el(ui, surface, Tag::Div, "sf-wr-viewport");
		ui.set_attr(viewport, "tabindex", "0");
		ui.set_attr(viewport, "role", "region");
		ui.set_attr(viewport, "aria-label", tr!("work_review.title"));
		let mut total = 0;
		let parts: Vec<_> = changes
			.files
			.iter()
			.map(|file| {
				let part = Part::new(ui, viewport, file, total, bar.is_some());
				total += part.hunks;
				part
			})
			.collect();
		if let Some(first) = parts.first() {
			ui.add_class(first.root, "on");
		} else {
			let empty = el(ui, viewport, Tag::Div, "sf-wr-empty");
			ui.append_text(empty, &tr!("work_review.no_files"));
		}
		let pane = Self {
			viewport,
			surface,
			controls,
			parts,
			total,
			current: Spot { file: 0, hunk: 0 },
			follow: Follow::Scroll,
			aim: None,
			fitted: 0.0,
			split: false,
		};
		if let Some(controls) = &pane.controls {
			for b in controls.layout {
				available(ui, b, total > 0);
			}
		}
		pane.show_layout(ui);
		pane.show_position(ui);
		pane
	}

	/// The current file; `None` in a review without files.
	pub(super) fn file(&self) -> Option<usize> {
		(!self.parts.is_empty()).then_some(self.current.file)
	}

	/// Whether a jump waits to land or the diff scrolled since the last fit.
	pub(super) fn fit_due(&self, ui: &Document) -> bool {
		matches!(self.follow, Follow::Due) || ui.node(self.viewport).scroll.y != self.fitted
	}

	pub(super) fn highlight_pending(&self) -> bool {
		self
			.parts
			.iter()
			.filter_map(|p| p.diff.as_ref())
			.any(RecordedDiff::highlight_pending)
	}

	fn show_layout(&self, ui: &mut Document) {
		ui.toggle_class(self.surface, "sf-wr-split", self.split);
		let Some(controls) = &self.controls else {
			return;
		};
		for (i, b) in controls.layout.into_iter().enumerate() {
			let on = (i == 1) == self.split;
			ui.toggle_class(b, "on", on);
			ui.set_attr(b, "aria-pressed", if on { "true" } else { "false" });
		}
	}

	fn show_position(&self, ui: &mut Document) {
		let Some(controls) = &self.controls else {
			return;
		};
		let at = self
			.parts
			.get(self.current.file)
			.map_or(0, |p| p.before + (self.current.hunk + 1).min(p.hunks));
		ui.set_text(controls.position, &format!("{at}/{}", self.total));
		for (b, delta) in controls.nav.into_iter().zip([-1, 1]) {
			available(ui, b, self.beside(delta).is_some());
		}
	}

	/// The change after (`delta` 1) or before (−1) the current one, passing
	/// over folded files.
	fn beside(&self, delta: isize) -> Option<Spot> {
		let Spot { file, hunk } = self.current;
		let part = self.parts.get(file)?;
		if delta > 0 {
			if part.steps() && hunk + 1 < part.hunks {
				return Some(Spot { file, hunk: hunk + 1 });
			}
			(file + 1..self.parts.len())
				.find(|&i| self.parts[i].steps())
				.map(|file| Spot { file, hunk: 0 })
		} else {
			if part.steps() && hunk > 0 {
				return Some(Spot { file, hunk: hunk - 1 });
			}
			(0..file)
				.rev()
				.find(|&i| self.parts[i].steps())
				.map(|file| Spot { file, hunk: self.parts[file].hunks - 1 })
		}
	}

	fn set_current(&mut self, ui: &mut Document, spot: Spot) {
		let old = std::mem::replace(&mut self.current, spot);
		if old == spot {
			return;
		}
		if old.file != spot.file {
			ui.remove_class(self.parts[old.file].root, "on");
			ui.add_class(self.parts[spot.file].root, "on");
		}
		if let Some(diff) = &mut self.parts[spot.file].diff {
			diff.set_current(ui, spot.hunk);
		}
		self.show_position(ui);
	}

	fn go(&mut self, ui: &mut Document, spot: Spot) {
		self.set_current(ui, spot);
		self.aim = None;
		self.follow = Follow::Due;
	}

	/// Brings file `file`'s header to the top.
	pub(super) fn jump(&mut self, ui: &mut Document, file: usize) {
		self.go(ui, Spot { file, hunk: 0 });
	}

	/// Goes to the next (`delta` 1) or previous (−1) change, across files.
	pub(super) fn step(&mut self, ui: &mut Document, delta: isize) {
		if let Some(spot) = self.beside(delta) {
			self.go(ui, spot);
		}
	}

	/// Folds file `file` to its header, or unfolds it. A header stuck to the
	/// top stays there as the rows under it go.
	pub(super) fn fold(&mut self, ui: &mut Document, file: usize, folded: bool) {
		let part = &mut self.parts[file];
		if part.folded == folded {
			return;
		}
		part.folded = folded;
		ui.toggle_class(part.root, "shut", folded);
		ui.set_attr(part.fold, "aria-expanded", if folded { "false" } else { "true" });
		let stuck = ui.offset_in(part.root, self.viewport).y < ui.node(self.viewport).scroll.y;
		if stuck || file == self.current.file {
			self.jump(ui, file);
		}
		self.show_position(ui);
	}

	/// Folds or unfolds the current file.
	pub(super) fn toggle_current(&mut self, ui: &mut Document) {
		if let Some(file) = self.file() {
			self.fold(ui, file, !self.parts[file].folded);
		}
	}

	/// Shows whether file `file` is reviewed; reviewed, it folds away.
	pub(super) fn mark(&mut self, ui: &mut Document, file: usize, reviewed: bool) {
		if let Some(mark) = self.parts[file].mark {
			ui.toggle_class(mark, "on", reviewed);
			ui.set_attr(mark, "aria-pressed", if reviewed { "true" } else { "false" });
		}
		self.fold(ui, file, reviewed);
	}

	/// The last file starting at or above content offset `y`.
	fn file_at(&self, ui: &Document, y: f32) -> usize {
		self
			.parts
			.partition_point(|p| ui.offset_in(p.root, self.viewport).y <= y)
			.saturating_sub(1)
	}

	/// The scroll offset that shows `spot` right under its file's header, or
	/// that header at the top for the file's first change.
	fn top(&self, ui: &Document, spot: Spot) -> f32 {
		let part = &self.parts[spot.file];
		let start = ui.offset_in(part.root, self.viewport).y;
		// The header covers as much of the view as it takes above the rows.
		start
			+ part
				.diff
				.as_ref()
				.filter(|_| spot.hunk > 0 && !part.folded)
				.map_or(0.0, |diff| diff.hunk_top(ui, spot.hunk))
	}

	/// The scroll offset a due or held jump lands at: where its seek aimed,
	/// else the current spot's.
	fn landing(&self, ui: &Document) -> f32 {
		self
			.aim
			.map_or_else(|| self.top(ui, self.current), |aim| self.aimed(ui, aim))
	}

	/// The scroll offset that puts the line `aim` names right under its file's
	/// header: by the rows once they are laid out, else by the section's
	/// height, which they settle.
	fn aimed(&self, ui: &Document, aim: Aim) -> f32 {
		let part = &self.parts[aim.file];
		let header = ui.box_size(part.head).h;
		let rows = part.diff.as_ref().filter(|d| d.indexed() && !part.folded);
		let at = rows.map_or_else(
			|| ui.offset_in(part.body, self.viewport).y + aim.at * ui.box_size(part.body).h,
			|diff| ui.offset_in(diff.body(), self.viewport).y + diff.offset(ui, aim.at),
		);
		at - header
	}

	/// Scrolls so the line `at` (0..=1) of the way through file `file` sits
	/// under its header, at once. A file whose rows are not built yet is only
	/// placed by its height, and lands exactly with the next [`Self::fit`],
	/// which builds them; the place then holds until the user scrolls.
	pub(super) fn seek(&mut self, ui: &mut Document, file: usize, at: f32) {
		let Some(last) = self.parts.len().checked_sub(1) else {
			return;
		};
		let aim =
			Aim { file: file.min(last), at: if at.is_nan() { 0.0 } else { at.clamp(0.0, 1.0) } };
		self.fold(ui, aim.file, false);
		let hunk = self.parts[aim.file]
			.diff
			.as_ref()
			.filter(|d| d.indexed())
			.map_or(0, |d| d.hunk_at(ui, d.offset(ui, aim.at) + LANDED));
		self.go(ui, Spot { file: aim.file, hunk });
		self.aim = Some(aim);
		let to = self.aimed(ui, aim);
		ui.set_scroll(self.viewport, 0.0, to);
	}

	/// What the view shows below the stuck header: the file most of it is,
	/// how far through its lines the view's edges are, and the lines
	/// themselves once the file's rows are built. `None` before the first
	/// layout.
	pub(super) fn in_view(&self, ui: &Document) -> Option<InView> {
		let page = ui.client_size(self.viewport).h;
		let header = ui.box_size(self.parts.first()?.head).h;
		let y = ui.node(self.viewport).scroll.y;
		let (top, bottom) = (y + header, y + page);
		if page <= 0.0 || bottom <= top {
			return None;
		}
		let body = |p: &Part| {
			let start = ui.offset_in(p.body, self.viewport).y;
			(start, start + ui.box_size(p.body).h)
		};
		let shown = |p: &Part| {
			let (start, end) = body(p);
			(end.min(bottom) - start.max(top)).max(0.0)
		};
		let file = (0..self.parts.len())
			.rev()
			.max_by(|&a, &b| shown(&self.parts[a]).total_cmp(&shown(&self.parts[b])))
			.filter(|&i| shown(&self.parts[i]) > 0.0)
			.unwrap_or_else(|| self.file_at(ui, y));
		let part = &self.parts[file];
		let rows = part.diff.as_ref().filter(|d| d.indexed() && !part.folded);
		Some(if let Some(diff) = rows {
			let base = ui.offset_in(diff.body(), self.viewport).y;
			let (lines, text) = diff.seen(ui, top - base, bottom - base, TEXT_LINES);
			InView {
				file,
				from: diff.share(ui, top - base),
				to: diff.share(ui, bottom - base),
				lines,
				text,
			}
		} else {
			let (start, end) = body(part);
			let share = |edge: f32| {
				if end > start {
					((edge - start) / (end - start)).clamp(0.0, 1.0)
				} else {
					0.0
				}
			};
			InView { file, from: share(top), to: share(bottom), lines: None, text: String::new() }
		})
	}

	/// Builds the rows of the files within a page of the view, or of where a
	/// due jump lands, and scrolls or follows the scroll. Whether it moved the
	/// scroll, to be fitted again.
	pub(super) fn fit(&mut self, cx: &mut Cx<'_>, changes: &Changes) -> bool {
		let page = cx.ui.client_size(self.viewport).h;
		if self.parts.is_empty() || page <= 0.0 {
			return false;
		}
		let y = if matches!(self.follow, Follow::Due) {
			self.landing(cx.ui)
		} else {
			cx.ui.node(self.viewport).scroll.y
		};
		for i in self.file_at(cx.ui, y - page)..self.parts.len() {
			let part = &mut self.parts[i];
			if cx.ui.offset_in(part.root, self.viewport).y > y + 2.0 * page {
				break;
			}
			if part.diff.is_some() || !part.steps() {
				continue;
			}
			let file = &changes.files[i];
			let root = el(cx.ui, part.body, Tag::Div, "sf-wr-diff");
			cx.ui.add_class(root, "sf-diff");
			cx.ui.add_class(part.body, "drawn");
			let mut diff = RecordedDiff::new(cx, root, &file.path, &file.hunks);
			if i == self.current.file {
				diff.set_current(cx.ui, self.current.hunk);
			}
			part.diff = Some(diff);
		}
		for diff in self.parts.iter_mut().filter_map(|p| p.diff.as_mut()) {
			diff.fit(cx, self.split);
		}
		self.settle(cx.ui)
	}

	/// Lands a due jump, and lands it again as the heights around it settle;
	/// once the user scrolls, the current spot follows the view instead.
	/// Whether it moved the scroll.
	fn settle(&mut self, ui: &mut Document) -> bool {
		let y = ui.node(self.viewport).scroll.y;
		let to = self.landing(ui);
		let max = ui.scroll_size(self.viewport).h - ui.client_size(self.viewport).h;
		let landed = (y - to).abs() <= LANDED || (to > y && y >= max - LANDED);
		let scrolled = std::mem::replace(&mut self.fitted, y) != y;
		match self.follow {
			Follow::Held if landed => {},
			Follow::Held if scrolled => {
				self.follow = Follow::Scroll;
				self.aim = None;
			},
			// Held, but what is above it or the end moved.
			Follow::Due | Follow::Held => {
				ui.scroll_to(self.viewport, 0.0, to, ScrollBehavior::Auto);
				self.fitted = ui.node(self.viewport).scroll.y;
				self.follow = Follow::Held;
				return self.fitted != y;
			},
			Follow::Scroll => {},
		}
		if matches!(self.follow, Follow::Scroll) {
			let file = self.file_at(ui, y + LANDED);
			let part = &self.parts[file];
			let into = y + LANDED - ui.offset_in(part.root, self.viewport).y;
			let hunk = part
				.diff
				.as_ref()
				.filter(|_| !part.folded)
				.map_or(0, |diff| diff.hunk_at(ui, into));
			self.set_current(ui, Spot { file, hunk });
		}
		false
	}

	pub(super) fn click(&mut self, ui: &mut Document, target: NodeId) -> Act {
		let hit = |node: NodeId| ui.inclusive_ancestors(target).any(|n| n == node);
		let controls = self.controls.as_ref();
		if let Some(i) = controls.and_then(|c| c.layout.iter().position(|&b| hit(b))) {
			let split = i == 1;
			if self.total > 0 && self.split != split {
				self.split = split;
				self.show_layout(ui);
				self.follow = Follow::Due;
			}
		} else if let Some(i) = controls.and_then(|c| c.nav.iter().position(|&b| hit(b))) {
			self.step(ui, if i == 0 { -1 } else { 1 });
		} else if let Some(file) = self.parts.iter().position(|p| hit(p.head)) {
			if self.parts[file].mark.is_some_and(hit) {
				return Act::Mark(file);
			}
			self.fold(ui, file, !self.parts[file].folded);
		}
		Act::Done
	}

	pub(super) fn key(&mut self, ui: &mut Document, key: &Key, shift: bool, line: f32) {
		let y = ui.node(self.viewport).scroll.y;
		// The stuck header covers the page's first rows.
		let header = self.parts.first().map_or(0.0, |p| ui.box_size(p.head).h);
		let page = ui.client_size(self.viewport).h - header;
		let to = match key {
			Key::Up => y - line,
			Key::Down => y + line,
			Key::PageUp => y - page,
			Key::PageDown => y + page,
			Key::Space if shift => y - page,
			Key::Space => y + page,
			Key::Home => 0.0,
			Key::End => ui.scroll_size(self.viewport).h,
			_ => return,
		};
		ui.set_scroll(self.viewport, 0.0, to);
	}
}
