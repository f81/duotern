//! What a chat changed, whole: every file its calls changed, laid out as the
//! review draws it, and where in that review the view is.
//!
//! [`files`] reads the transcript; [`View::review_open`] shows the same files
//! as a diff filling the pane, and [`View::review_seek`] and
//! [`View::review_in_view`] move and read it by a file's share of lines, the
//! unit [`Run`]s are counted in.
//!
//! [`View`]: crate::View
//! [`View::review_open`]: crate::View::review_open
//! [`View::review_seek`]: crate::View::review_seek
//! [`View::review_in_view`]: crate::View::review_in_view

use stencil_term::{Document, Node};

use crate::{
	kinds::diff::{self, Hunk, Op},
	props::Props,
	work_changes::{self, Changes},
};

/// The most lines [`InView::text`] holds.
pub(crate) const TEXT_LINES: usize = 40;

/// What a run of lines is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunKind {
	/// Lines the change left as they were.
	Context,
	/// Lines the change added.
	Added,
	/// Lines the change removed.
	Removed,
	/// Lines the recorded patches skip between two of their hunks.
	Gap,
}

/// Consecutive lines of one kind in a changed file, as the review lays them out
/// from top to bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
	/// What the lines are.
	pub kind:  RunKind,
	/// How many there are. A gap's are those the review's fold row counts, or
	/// one where the patches leave that count unknown.
	pub lines: u32,
}

/// A file the chat's calls changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMap {
	/// Its path, relative to the program's directory when below it.
	pub path:    String,
	/// The lines its calls added in all.
	pub added:   u64,
	/// The lines its calls removed in all.
	pub removed: u64,
	/// Its lines in review order. Empty when the calls recorded counts but no
	/// lines.
	pub runs:    Vec<Run>,
}

/// What of an open review is in view.
#[derive(Clone, Debug, PartialEq)]
pub struct InView {
	/// The file most of the view shows: its place in [`files`].
	pub file:  usize,
	/// The share of its lines above the view's top edge, and above its bottom
	/// edge (0..=1), below the sticky file header.
	pub from:  f32,
	/// See [`Self::from`].
	pub to:    f32,
	/// The first and last new-side line numbers in view; `None` when only
	/// removed lines are.
	pub lines: Option<(u32, u32)>,
	/// Those lines as a patch reads them, each starting with a space, `+` or
	/// `-`, at most 40 of them.
	pub text:  String,
}

/// Every file the chat's calls changed, over its whole transcript, in the order
/// the review lists them. `dir` as `Env::dir`.
pub fn files(doc: &Document, dir: &str) -> Vec<FileMap> {
	capture(doc, dir)
		.files
		.iter()
		.map(|file| FileMap {
			path:    file.path.clone(),
			added:   file.added,
			removed: file.removed,
			runs:    runs(&file.hunks),
		})
		.collect()
}

/// The changes of every call in the transcript's main region, in the order
/// the review lists their files. A program may lay a turn out in columns of
/// its own, so a call counts at any depth; the calls nested in one are the
/// capture's own to read. A hidden block is not part of the chat the user
/// sees.
pub(crate) fn capture(doc: &Document, dir: &str) -> Changes {
	fn calls<'a>(doc: &'a Document, node: &'a Node, out: &mut Vec<&'a str>) {
		for child in doc.children(node) {
			if Props(child.props()).flag("hidden") {
				continue;
			}
			if work_changes::tool(child).is_some() {
				out.push(child.id());
			} else {
				calls(doc, child, out);
			}
		}
	}

	let mut found = Vec::new();
	if let Some(main) = doc.get("main") {
		calls(doc, main, &mut found);
	}
	Changes::capture(doc, found.into_iter(), dir).folders_first()
}

/// The lines of `hunks`, in the order the diff shows them: a change's removed
/// lines before its added ones, and a gap where the patches skip lines.
fn runs(hunks: &[Hunk]) -> Vec<Run> {
	let mut runs: Vec<Run> = Vec::new();
	let mut push = |kind: RunKind, lines: usize| {
		let lines = u32::try_from(lines).unwrap_or(u32::MAX);
		if lines == 0 {
			return;
		}
		match runs.last_mut() {
			Some(last) if last.kind == kind => last.lines = last.lines.saturating_add(lines),
			_ => runs.push(Run { kind, lines }),
		}
	};
	let mut end = [0; 2];
	for hunk in hunks.iter().filter(|h| !h.lines.is_empty()) {
		let at = diff::span(hunk, end);
		end = at.end;
		// A gap the patches cannot count is shown as one line.
		push(RunKind::Gap, at.gap.unwrap_or(1));
		let mut lines = hunk.lines.iter().map(|(op, _)| *op).peekable();
		while let Some(op) = lines.next() {
			if op == Op::Ctx {
				push(RunKind::Context, 1);
				continue;
			}
			let mut block = [usize::from(op == Op::Del), usize::from(op == Op::Add)];
			while let Some(op) = lines.next_if(|op| *op != Op::Ctx) {
				block[usize::from(op == Op::Add)] += 1;
			}
			push(RunKind::Removed, block[0]);
			push(RunKind::Added, block[1]);
		}
	}
	runs
}
