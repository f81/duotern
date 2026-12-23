//! What a parked pane's card, or an agent's tile on two screens
//! ([`crate::view::duo`]), says ([`Digest`]): where its plan stands, what
//! it does now or waits on, the trail of its tool calls, how full its
//! context is and which folders it edited.
//!
//! An agent's chat document says most of it ([`Chat`], read once per version
//! of the document, [`Reads`]): the todo list its dock shows (else the
//! transcript's last), its tool calls in order, the reply it ended on, the
//! context meter of its composer and the files its tools changed. The pane says
//! the rest: its standing ([`Group`]), what its program reports and, for a
//! shell, the commands it ran.
//!
//! Edits are what the document's tools say they changed: a file changed by a
//! command (`sed`, `git checkout`) is not known here, and neither are the
//! oldest turns of a long transcript, which the terminal no longer holds.

use std::{
	cmp::Reverse,
	path::{Path, PathBuf},
	sync::Arc,
};

use jiff::Timestamp;
use serde_json::Value as Json;
use stencil_hash::HashMap;
use stencil_i18n::tr;
use stencil_term::{
	ProgressState,
	status::Blocker,
	surface::{
		Document, EpochId, Kind, Node,
		part::{self, Chat as Part},
	},
};

use crate::{
	plugins::ops::agents::{chat, content, find, role},
	session::{Pane, Session},
	view::standing::{Group, span},
};

/// How many tool calls a trail shows: the last ones.
pub(super) const TRAIL: usize = 14;
/// The longest line a card keeps of a reply or a question (chars).
const GIST: usize = 160;
/// Tools that change files, whatever their counts say.
const EDITS: [&str; 5] = ["edit", "write", "multi_edit", "apply_patch", "notebook_edit"];
/// Tools that only look.
const READS: [&str; 9] =
	["read", "grep", "find", "glob", "ls", "search", "web_search", "web_fetch", "fetch"];

/// One todo of a plan, as its box shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::view) enum Step {
	/// Done, or dropped.
	Done,
	/// Under way.
	Now,
	/// Still to do.
	Todo,
}

/// An agent's todo list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::view) struct Plan {
	/// Every todo, in order.
	pub steps: Vec<Step>,
	/// The todo under way, else the next one, else `All done`.
	pub label: String,
}

impl Plan {
	/// How many todos are done.
	pub fn done(&self) -> usize {
		self.steps.iter().filter(|&&s| s == Step::Done).count()
	}
}

/// How far a tool call reaches: the height of its tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::view) enum Reach {
	/// It looked something up.
	Read,
	/// It ran something.
	Run,
	/// It changed files.
	Edit,
}

/// How a tool call went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::view) enum Went {
	/// It finished.
	Well,
	/// It failed.
	Wrong,
	/// It still runs.
	Running,
}

/// One tool call on a trail (a shell's: one command).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::view) struct Tick {
	/// How far it reached.
	pub reach: Reach,
	/// How it went.
	pub went:  Went,
}

/// A file an agent's tools changed, and by how many lines.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Edit {
	path:    PathBuf,
	added:   u32,
	removed: u32,
}

/// A folder on a card's changes receipt.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::view) struct Folder {
	/// The directory, relative to the pane where possible.
	pub label:   String,
	/// Lines added by the pane's tools.
	pub added:   u64,
	/// Lines removed by the pane's tools.
	pub removed: u64,
}

/// The two folders with the most line changes, and a count of the rest.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::view) struct Receipt {
	/// Folders in order of decreasing changes, ties by path.
	pub folders: Vec<Folder>,
	/// How many folders did not fit in the receipt.
	pub more:    usize,
}

impl Receipt {
	fn of(folders: HashMap<PathBuf, [u64; 2]>, cwd: &Path) -> Option<Arc<Self>> {
		if folders.is_empty() {
			return None;
		}
		let more = folders.len().saturating_sub(2);
		let mut top = [None, None];
		for (path, [added, removed]) in folders {
			let ranked = (Reverse(added + removed), path, [added, removed]);
			if top[0].as_ref().is_none_or(|first| &ranked < first) {
				top[1] = top[0].replace(ranked);
			} else if top[1].as_ref().is_none_or(|second| &ranked < second) {
				top[1] = Some(ranked);
			}
		}
		let folders = top
			.into_iter()
			.flatten()
			.map(|(_, path, [added, removed])| {
				let path = path.strip_prefix(cwd).unwrap_or(&path);
				let label = if path.is_empty() {
					String::from("./")
				} else if path.parent().is_none() {
					path.display().to_string()
				} else {
					format!("{}/", path.display())
				};
				Folder { label, added, removed }
			})
			.collect();
		Some(Arc::new(Self { folders, more }))
	}
}

/// The tool an agent runs now.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Tool {
	/// Its node, whose age is how long it has run.
	id:     String,
	/// Its verb (`Bash`).
	title:  String,
	/// What it works on: a command, a path.
	target: String,
}

/// The last thing an agent's transcript shows it doing, in document order.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Latest {
	/// A thought, with the last line it streamed.
	Thinking(String),
	/// Reply text, with its last line.
	Writing(String),
	/// A tool call that ended: its verb, what it worked on and how it went.
	Tool { title: String, target: String, went: Went },
}

/// What an agent's chat says, read once per version of its document.
#[derive(Clone, Debug, Default, PartialEq)]
struct Chat {
	/// Its todo list.
	plan:    Plan,
	/// Its last [`TRAIL`] tool calls, oldest first.
	trail:   Vec<Tick>,
	/// How many tool calls its transcript holds.
	calls:   usize,
	/// The tool running now.
	running: Option<Tool>,
	/// What it did last, for a turn between tool calls.
	latest:  Option<Latest>,
	/// What it asks you: its composer's question, else what the tool
	/// waiting for approval would do.
	asks:    Option<String>,
	/// What its last failed tool worked on.
	failed:  Option<String>,
	/// The first line of the reply it ended on.
	said:    Option<String>,
	/// How full its context window is (0 to 1).
	context: Option<f32>,
	/// The changes receipt, shared with the visible card.
	receipt: Option<Arc<Receipt>>,
}

impl Chat {
	/// Reads chat document `doc` of an agent working in `cwd`, which its
	/// tools' relative paths are under.
	fn read(doc: &Document, cwd: &Path) -> Self {
		let mut reading = Reading {
			doc,
			cwd,
			chat: Self::default(),
			list: None,
			reply: None,
			replying: false,
			folders: HashMap::default(),
		};
		if let Some(main) = doc.get("main") {
			reading.walk(main);
		}
		let Reading { mut chat, list, reply, folders, .. } = reading;
		chat.receipt = Receipt::of(folders, cwd);
		let dock = doc.get("dock");
		let within = |test: &dyn Fn(&Node) -> bool| dock.and_then(|d| find(doc, d, &test));
		// The dock's list is the current one; the transcript's are as they
		// were when each was written.
		if let Some(list) = within(&|n| n.kind() == Kind::Checklist).or(list) {
			chat.plan = plan(list);
		}
		if let Some(asking) = within(&|n| part::composer(n) == Some("composer") && part::asks(n)) {
			chat.asks = gist(&content(doc, asking)).or(chat.asks);
		}
		chat.said = reply.and_then(|r| gist(&content(doc, r)));
		chat.context = within(&|n| n.kind() == Kind::Meter && role(n) == "omp.composer.context")
			.and_then(|m| m.prop("value")?.as_f64())
			.map(|v| {
				#[expect(clippy::cast_possible_truncation, reason = "a fraction")]
				let v = v.clamp(0.0, 1.0) as f32;
				v
			});
		let cut = chat.trail.len().saturating_sub(TRAIL);
		chat.trail.drain(..cut);
		chat
	}
}

/// The agents' chats, each read once per version of its document.
#[derive(Default)]
pub(in crate::view) struct Reads(HashMap<u64, Read>);

/// What is kept of a pane's chat between reads.
#[derive(Default)]
struct Read {
	/// The document epoch `chat` was read at.
	epoch: Option<EpochId>,
	/// Where its agent works.
	cwd:   PathBuf,
	/// What its chat says.
	chat:  Chat,
}

impl Reads {
	/// Pane `p`'s digest in session `s` at `now`; its chat is read again
	/// only once its document or its agent's directory changed.
	pub fn digest(&mut self, s: &Session, p: &Pane, now: Timestamp) -> Digest {
		let Some(surface) = chat(p) else {
			return Digest::of(s, p, None, now);
		};
		let doc = surface.doc();
		let read = self.0.entry(p.id).or_default();
		let epoch = doc.epoch();
		if read.epoch != Some(epoch) || read.cwd != p.dir.path {
			read.cwd.clone_from(&p.dir.path);
			read.chat = Chat::read(doc, &read.cwd);
			read.epoch = Some(epoch);
		}
		Digest::of(s, p, Some(&read.chat), now)
	}

	/// Forgets the panes `keep` does not hold.
	pub fn retain(&mut self, keep: impl Fn(u64) -> bool) {
		self.0.retain(|&pane, _| keep(pane));
	}

	/// Forgets every pane.
	pub fn clear(&mut self) {
		self.0.clear();
	}
}

/// A walk of a chat's transcript.
struct Reading<'a> {
	/// The document.
	doc:      &'a Document,
	/// Where its agent works.
	cwd:      &'a Path,
	/// What it read so far.
	chat:     Chat,
	/// The transcript's last todo list.
	list:     Option<&'a Node>,
	/// Its last reply.
	reply:    Option<&'a Node>,
	/// The walk is inside a reply: its text is what the agent writes.
	replying: bool,
	/// Added and removed lines by directory, discarded after building the
	/// receipt.
	folders:  HashMap<PathBuf, [u64; 2]>,
}

impl<'a> Reading<'a> {
	/// Reads `node` and what is under it; a tool call's own content is its
	/// output, read only for the files it names.
	fn walk(&mut self, node: &'a Node) {
		if node.prop("hidden").and_then(Json::as_bool) == Some(true) {
			return;
		}
		match node.kind() {
			Kind::Tool => return self.tool(node),
			Kind::Checklist => {
				self.list = Some(node);
				return;
			},
			_ => {},
		}
		match part::chat(node) {
			Some(Part::Thought) => {
				let head = text(node, "head");
				let body = self
					.doc
					.children(node)
					.filter(|child| Some(child.id()) != head)
					.map(|child| content(self.doc, child))
					.collect::<Vec<_>>()
					.join("\n");
				if let Some(line) = tail(&body) {
					self.chat.latest = Some(Latest::Thinking(line));
				}
				return;
			},
			Some(Part::Note) => return,
			Some(Part::Reply) => self.reply = Some(node),
			_ => {},
		}
		if self.replying && matches!(node.kind(), Kind::Md | Kind::Text) {
			if let Some(line) = tail(&content(self.doc, node)) {
				self.chat.latest = Some(Latest::Writing(line));
			}
			return;
		}
		let replying = self.replying;
		self.replying |= part::chat(node) == Some(Part::Reply);
		for child in self.doc.children(node) {
			self.walk(child);
		}
		self.replying = replying;
	}

	/// Counts tool call `node`: its tick, what it runs, asks or failed at,
	/// and the files it changed (none when it failed).
	fn tool(&mut self, node: &'a Node) {
		let name = text(node, "name").unwrap_or_default();
		let status = text(node, "status").unwrap_or("pending");
		let went = match status {
			"running" => Went::Running,
			"error" => Went::Wrong,
			_ => Went::Well,
		};
		let edits = if went == Went::Wrong {
			Vec::new()
		} else {
			self.edits(node, name)
		};
		let reach = if !edits.is_empty() || EDITS.contains(&name) {
			Reach::Edit
		} else if READS.contains(&name) {
			Reach::Read
		} else {
			Reach::Run
		};
		let target = || plain(node.prop("target"));
		let chat = &mut self.chat;
		chat.calls += 1;
		chat.trail.push(Tick { reach, went });
		match status {
			"running" => {
				let title = text(node, "title").unwrap_or(name).to_owned();
				chat.running = Some(Tool { id: node.id().to_owned(), title, target: target() });
			},
			"ask" => chat.asks = Some(target()),
			"error" => chat.failed = Some(target()),
			_ => {},
		}
		chat.latest = (went != Went::Running).then(|| Latest::Tool {
			title: text(node, "title").unwrap_or(name).to_owned(),
			target: target(),
			went,
		});
		for edit in edits {
			let Some(folder) = edit.path.parent() else {
				continue;
			};
			let added = u64::from(edit.added);
			let removed = u64::from(edit.removed);
			if let Some(lines) = self.folders.get_mut(folder) {
				lines[0] += added;
				lines[1] += removed;
			} else {
				self.folders.insert(folder.to_path_buf(), [added, removed]);
			}
		}
	}

	/// The files tool `node`, called `name`, changed.
	///
	/// A tool that changed several heads a section with each one's path and
	/// counts; one that changed a single file names it as its target and
	/// counts its lines in its `meta` (`+8 −1`; a written file's `130
	/// lines`). A tool that names a file without such counts changed it only
	/// when its name says so ([`EDITS`]).
	fn edits(&self, node: &'a Node, name: &str) -> Vec<Edit> {
		let files: Vec<Edit> = self
			.doc
			.children(node)
			.filter_map(|section| self.section(section))
			.collect();
		if !files.is_empty() {
			return files;
		}
		let counts = node
			.prop("meta")
			.and_then(Json::as_array)
			.into_iter()
			.flatten()
			.find_map(|meta| counts(&plain(Some(meta)), name == "write"));
		if counts.is_none() && !EDITS.contains(&name) {
			return Vec::new();
		}
		let Some(path) = self.path(node) else {
			return Vec::new();
		};
		let (added, removed) = counts.unwrap_or_default();
		vec![Edit { path, added, removed }]
	}

	/// The file a section of a tool's content is about, when its head names
	/// one (a `path` span) with the lines added and removed there (its
	/// `ins` and `del` spans).
	fn section(&self, node: &Node) -> Option<Edit> {
		let head = node.prop("head")?.as_array()?;
		let span = |style: &str| {
			head
				.iter()
				.find(|s| s.get("s").and_then(Json::as_str) == Some(style))
				.and_then(|s| s.get("t")?.as_str())
		};
		let path = span("path")?.trim();
		let count = |style: &str| {
			span(style)
				.and_then(|t| t.trim().trim_start_matches(['+', '-', '−']).parse().ok())
				.unwrap_or(0)
		};
		Some(Edit { path: self.cwd.join(path), added: count("ins"), removed: count("del") })
	}

	/// The file tool `node` works on: its link's (`href`, a `file:` URL),
	/// else its `path` target without the lines it names (`src/a.rs:13-36`),
	/// under the agent's directory.
	fn path(&self, node: &Node) -> Option<PathBuf> {
		// The web client has no file URLs to read: its cards go by the target.
		#[cfg(native)]
		{
			let linked = text(node, "href")
				.and_then(|href| url::Url::parse(href).ok())
				.filter(|url| url.scheme() == "file")
				.and_then(|url| url.to_file_path().ok());
			if linked.is_some() {
				return linked;
			}
		}
		if text(node, "targetKind") != Some("path") {
			return None;
		}
		let target = plain(node.prop("target"));
		let path = match target.rsplit_once(':') {
			Some((path, lines))
				if !lines.is_empty() && lines.bytes().all(|b| b.is_ascii_digit() || b == b'-') =>
			{
				path
			},
			_ => &target,
		};
		(!path.is_empty()).then(|| self.cwd.join(path))
	}
}

/// String prop `key` of `node`.
fn text<'a>(node: &'a Node, key: &str) -> Option<&'a str> {
	node.prop(key).and_then(Json::as_str)
}

/// The text of a prop that is a string or a list of spans.
fn plain(value: Option<&Json>) -> String {
	match value {
		Some(Json::String(text)) => text.clone(),
		Some(Json::Array(spans)) => spans
			.iter()
			.filter_map(|span| span.get("t").and_then(Json::as_str))
			.collect(),
		_ => String::new(),
	}
}

/// The lines added and removed that `meta` counts (`+8 −1`), or the lines
/// of a `whole` file just written (`130 lines`); `None` when it counts
/// neither.
fn counts(meta: &str, whole: bool) -> Option<(u32, u32)> {
	let (mut added, mut removed, mut counted) = (0, 0, false);
	for word in meta.split_whitespace() {
		if let Some(n) = word.strip_prefix('+').and_then(|n| n.parse::<u32>().ok()) {
			added += n;
			counted = true;
		} else if let Some(n) = word
			.strip_prefix(['-', '−'])
			.and_then(|n| n.parse::<u32>().ok())
		{
			removed += n;
			counted = true;
		}
	}
	if counted {
		return Some((added, removed));
	}
	let (lines, unit) = meta.trim().split_once(' ')?;
	(whole && unit.starts_with("line")).then(|| lines.parse().ok().map(|n| (n, 0)))?
}

/// The todo list of checklist `node`: its phases' items in order.
fn plan(node: &Node) -> Plan {
	let mut steps = Vec::new();
	let (mut now, mut next) = (None, None);
	let items = node
		.prop("phases")
		.and_then(Json::as_array)
		.into_iter()
		.flatten()
		.filter_map(|phase| phase.get("items")?.as_array())
		.flatten();
	for item in items {
		let label = || plain(item.get("text"));
		steps.push(match item.get("status").and_then(Json::as_str) {
			Some("done" | "dropped") => Step::Done,
			Some("active") if now.is_none() => {
				now = Some(label());
				Step::Now
			},
			_ => {
				next.get_or_insert_with(label);
				Step::Todo
			},
		});
	}
	let label = match now.or(next) {
		Some(label) => label,
		None if steps.is_empty() => String::new(),
		None => tr!("blocks.park.all_done").into_owned(),
	};
	Plan { steps, label }
}

/// The first line of `text` that says something, without the Markdown that
/// leads it, at most [`GIST`] chars.
fn gist(text: &str) -> Option<String> {
	let line = text
		.lines()
		.map(|line| line.trim().trim_start_matches(['#', '>', '-', '*', ' ']))
		.find(|line| !line.is_empty())?;
	let end = line
		.char_indices()
		.nth(GIST)
		.map_or(line.len(), |(at, _)| at);
	Some(line[..end].to_owned())
}

/// The last line of `text` that says something, at most its last [`GIST`]
/// chars: where streaming text stands.
fn tail(text: &str) -> Option<String> {
	let line = text.lines().map(str::trim).rfind(|line| !line.is_empty())?;
	let start = line
		.char_indices()
		.rev()
		.nth(GIST.saturating_sub(1))
		.map_or(0, |(at, _)| at);
	let cut = if start > 0 { "…" } else { "" };
	Some(format!("{cut}{}", &line[start..]))
}

/// How long `ms` is, as a running timer shows it (`8s`, `1m 12s`, `1h 02m`).
fn timer(ms: i64) -> String {
	let secs = (ms / 1000).max(0);
	let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
	if h > 0 {
		tr!("blocks.park.h_h_m_m", h = h, m = format!("{m:02}"))
	} else if m > 0 {
		tr!("blocks.park.m_m_s_s", m = stencil_i18n::Arg::display(&m), s = format!("{s:02}"))
	} else {
		tr!("blocks.park.s_s", s = stencil_i18n::Arg::display(&s))
	}
}

/// What a card shows of its pane.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::view) struct Digest {
	/// Its standing: the column it is dealt into.
	pub group:   Group,
	/// When it came into that state, when something says.
	pub since:   Option<Timestamp>,
	/// How long it has been at it, or how long ago it stopped ([`span`]);
	/// empty when nothing says.
	pub at:      String,
	/// Its todo list (none: empty).
	pub plan:    Plan,
	/// What it does now, waits on or ended with, in a few words.
	pub head:    String,
	/// How far the work under way got (percent), when its program says.
	pub percent: Option<u8>,
	/// What that is about: a command, a question, the reply it ended on.
	pub line:    String,
	/// Its last tool calls (a shell's: its last commands), oldest first.
	pub trail:   Vec<Tick>,
	/// How many tool calls its transcript holds (a shell's: none counted).
	pub calls:   usize,
	/// How full its context window is (0 to 1).
	pub context: Option<f32>,
	/// The folders changed by its tools.
	pub receipt: Option<Arc<Receipt>>,
}

impl Digest {
	/// Pane `p`'s digest in session `s` at `now`; `read` is what its chat
	/// says, when it shows one.
	fn of(s: &Session, p: &Pane, read: Option<&Chat>, now: Timestamp) -> Self {
		let group = Group::of(p);
		let since = p.signals.since.or_else(|| match group {
			Group::Working => p.commands.run_mark.map(|(at, _)| at),
			_ => p.commands.ran.front().map(|ran| ran.at),
		});
		let (head, percent, line) = doing(s, p, read, group);
		let (trail, calls) = match read {
			Some(read) => (read.trail.clone(), read.calls),
			None => (commands(p), 0),
		};
		Self {
			group,
			since,
			at: since.map_or_default(|since| span(group, since, now)),
			plan: read.map_or_default(|r| r.plan.clone()),
			head,
			percent,
			line,
			trail,
			calls,
			context: read.and_then(|r| r.context),
			receipt: read.and_then(|r| r.receipt.clone()),
		}
	}
}

/// A shell's trail: the commands it ran, oldest first, then the one running.
fn commands(p: &Pane) -> Vec<Tick> {
	let ran = p.commands.ran.iter().rev().map(|ran| Tick {
		reach: Reach::Run,
		went:  if ran.status == 0 {
			Went::Well
		} else {
			Went::Wrong
		},
	});
	let running = p
		.commands
		.running
		.as_ref()
		.map(|_| Tick { reach: Reach::Run, went: Went::Running });
	let mut trail: Vec<Tick> = ran.chain(running).collect();
	let cut = trail.len().saturating_sub(TRAIL);
	trail.drain(..cut);
	trail
}

/// What pane `p` of group `group` does, waits on or ended with: a few
/// words, its progress and what it is about.
fn doing(s: &Session, p: &Pane, read: Option<&Chat>, group: Group) -> (String, Option<u8>, String) {
	let record = p.status();
	let message = record
		.and_then(|r| r.msg.as_deref().or(r.title.as_deref()))
		.map(str::trim)
		.filter(|m| !m.is_empty())
		.map(str::to_owned);
	// A shell's command: the one running, else the last one.
	let command = || {
		let line = p
			.commands
			.running
			.as_ref()
			.map(|run| &run.line)
			.or_else(|| p.commands.last.as_ref().map(|last| &last.line))?;
		(!line.is_empty()).then(|| format!("$ {line}"))
	};
	// What the inbox keeps of what happened there unseen.
	let noted = || {
		let entry = s.inbox.entries().iter().rev().find(|e| e.pane == p.id)?;
		(!entry.detail.is_empty()).then(|| entry.detail.clone())
	};
	match group {
		Group::Waiting => {
			let head = match record.and_then(|r| r.blocker) {
				Some(Blocker::Permission) => tr!("blocks.park.needs_your_approval").into_owned(),
				Some(Blocker::Question) => tr!("blocks.park.asks_you_a_question").into_owned(),
				Some(Blocker::Auth) => tr!("blocks.park.needs_you_to_sign_in").into_owned(),
				None => tr!("blocks.park.waiting_for_you").into_owned(),
			};
			let line = read
				.and_then(|r| r.asks.clone())
				.or(message)
				.or_else(noted)
				.unwrap_or_default();
			(head, None, line)
		},
		Group::Failed => {
			let line = read
				.and_then(|r| r.failed.clone())
				.or_else(command)
				.unwrap_or_default();
			(message.unwrap_or_else(|| super::status(p)), None, line)
		},
		Group::Working => {
			let percent = p
				.progress()
				.filter(|&(state, _)| state == ProgressState::Set)
				.map(|(_, percent)| percent);
			let (head, line) = match read.and_then(|r| r.running.as_ref()) {
				Some(tool) => {
					let ran = chat(p).and_then(|surface| {
						let clock = p.term.as_ref()?.screen().surfaces().clock();
						surface.doc().get(&tool.id)?.age_at(clock)
					});
					let head = match ran {
						Some(ms) => format!("{} · {}", tool.title, timer(ms)),
						None => tool.title.clone(),
					};
					(head, tool.target.clone())
				},
				None => match read.and_then(|r| r.latest.as_ref()) {
					Some(Latest::Thinking(line)) => (String::from("thinking"), line.clone()),
					Some(Latest::Writing(line)) => (String::from("writing"), line.clone()),
					Some(Latest::Tool { title, target, went }) => {
						let how = if *went == Went::Wrong {
							"failed"
						} else {
							"done"
						};
						(
							tr!(
								"blocks.park.title_how",
								title = stencil_i18n::Arg::display(&title),
								how = stencil_i18n::Arg::display(&how)
							),
							target.clone(),
						)
					},
					None if read.is_some() => (String::from("working"), message.unwrap_or_default()),
					None => (String::from("running"), command().or(message).unwrap_or_default()),
				},
			};
			(head, percent, line)
		},
		Group::Done => {
			let line = read
				.and_then(|r| r.said.clone())
				.or(message)
				.or_else(command)
				.or_else(noted)
				.unwrap_or_default();
			(tr!("blocks.park.finished_not_seen_yet").into_owned(), None, line)
		},
		Group::Idle => match read.and_then(|r| r.said.clone()) {
			Some(line) => (tr!("blocks.park.idle_last_said").into_owned(), None, line),
			None => (super::status(p), None, command().unwrap_or_default()),
		},
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	/// What a chat whose transcript holds `main` and whose dock holds `dock`
	/// reads as, for an agent working in `/repo`.
	fn read(main: &Json, dock: &Json) -> Chat {
		let mut screen = stencil_term::Screen::with_config(160, 48, stencil_term::Config {
			surfaces: true,
			..stencil_term::Config::default()
		});
		let hello = json!({"q": "hello", "v": [1], "app": "agent", "features": ["send"]});
		let open = json!({"id": "s:1", "mode": "inline", "chat": true});
		let frame = json!({"sf": "s:1", "s": 1, "ops": [
			["add", "main", "s:1", null, {"id": "main", "k": "col", "c": main}],
			["add", "dock", "s:1", null, {"id": "dock", "k": "col", "c": dock}],
		]});
		for (verb, body) in [("q", hello), ("o", open), ("f", frame)] {
			screen.feed(format!("\x1b_tsp;{verb};{body}\x1b\\").as_bytes());
		}
		let surface = screen
			.surfaces()
			.iter()
			.find(|surface| surface.chat())
			.expect("a chat");
		Chat::read(surface.doc(), Path::new("/repo"))
	}

	fn tool(id: &str, name: &str, status: &str, more: Json) -> Json {
		let mut props = json!({"name": name, "title": name, "status": status});
		for (key, value) in more.as_object().expect("props") {
			props[key] = value.clone();
		}
		json!({"id": id, "k": "tool", "p": props})
	}

	#[test]
	fn the_docks_todo_list_is_the_plan() {
		let list = |id: &str, statuses: &[&str]| {
			let items: Vec<Json> = statuses
				.iter()
				.enumerate()
				.map(
					|(i, s)| json!({"id": format!("{id}.{i}"), "text": format!("todo {i}"), "status": s}),
				)
				.collect();
			json!({"id": id, "k": "checklist", "p": {"phases": [{"id": "p", "items": items}]}})
		};
		// The transcript's list is older than the dock's.
		let chat = read(
			&json!([list("old", &["done", "pending"])]),
			&json!([list("hud", &["done", "dropped", "active", "blocked", "pending"])]),
		);
		let steps = [Step::Done, Step::Done, Step::Now, Step::Todo, Step::Todo];
		assert_eq!(chat.plan, Plan { steps: steps.to_vec(), label: String::from("todo 2") });
		assert_eq!(chat.plan.done(), 2);
		// Without a dock list, the transcript's last one; nothing under way:
		// the next todo.
		let chat = read(&json!([list("a", &["done"]), list("b", &["done", "pending"])]), &json!([]));
		assert_eq!(chat.plan.label, "todo 1");
		let chat = read(&json!([list("a", &["done", "dropped"])]), &json!([]));
		assert_eq!(chat.plan.label, "All done");
		assert_eq!(read(&json!([]), &json!([])).plan, Plan::default());
	}

	#[test]
	fn tool_calls_leave_a_trail_and_say_what_runs() {
		let chat = read(
			&json!([{"id": "r", "k": "col", "p": {"chatPart": "reply"}, "c": [
				tool("t1", "grep", "done", json!({"target": "needle"})),
				tool("t2", "bash", "error", json!({"target": "cargo test", "targetKind": "command"})),
				tool("t3", "edit", "done", json!({"target": "src/a.rs:3", "targetKind": "path", "meta": ["+2 −1"]})),
				tool("t4", "bash", "running", json!({"title": "Bash", "target": "cargo bench"})),
			]}]),
			&json!([]),
		);
		let tick = |reach, went| Tick { reach, went };
		assert_eq!(chat.trail, [
			tick(Reach::Read, Went::Well),
			tick(Reach::Run, Went::Wrong),
			tick(Reach::Edit, Went::Well),
			tick(Reach::Run, Went::Running),
		]);
		assert_eq!(chat.calls, 4);
		assert_eq!(chat.failed.as_deref(), Some("cargo test"));
		let running = chat.running.expect("a tool runs");
		assert_eq!((running.title.as_str(), running.target.as_str()), ("Bash", "cargo bench"));
	}

	#[test]
	fn a_long_trail_keeps_its_last_calls_and_counts_them_all() {
		let calls: Vec<Json> = (0..TRAIL + 6)
			.map(|i| tool(&format!("t{i}"), if i < 6 { "read" } else { "bash" }, "done", json!({})))
			.collect();
		let chat = read(&json!(calls), &json!([]));
		assert_eq!(chat.calls, TRAIL + 6);
		assert_eq!(chat.trail.len(), TRAIL);
		assert!(chat.trail.iter().all(|t| t.reach == Reach::Run), "the oldest calls are cut");
	}

	#[test]
	fn a_receipt_ranks_folders_by_line_changes_and_counts_the_rest() {
		let chat = read(
			&json!([
				// A link beats the target as written.
				tool("e1", "edit", "done", json!({
					"target": "ignored/a.rs:13-36", "targetKind": "path",
					"href": "file:///repo/src/a%20b.rs", "meta": ["+8 −1"],
				})),
				tool("e2", "edit", "done", json!({"target": "src/c.rs:1", "targetKind": "path", "meta": ["+3 -2"]})),
				// The same file again adds up.
				tool("e3", "edit", "done", json!({"target": "src/c.rs", "targetKind": "path", "meta": ["+1"]})),
				tool("w", "write", "done", json!({"target": "docs/new.md", "targetKind": "path", "meta": ["130 lines"]})),
				// A failed edit changed nothing; a read names a file it left alone.
				tool("x", "edit", "error", json!({"target": "src/d.rs", "targetKind": "path", "meta": ["+9"]})),
				tool("r", "read", "done", json!({"target": "src/e.rs", "targetKind": "path", "meta": ["40 lines"]})),
				// Several files: a section each.
				{"id": "m", "k": "tool", "p": {"name": "edit", "status": "done", "target": "2 files", "meta": ["+2 −3"]}, "c": [
					{"id": "m.1", "k": "section", "p": {"head": [{"t": "lib/x.rs", "s": "path"}, {"t": " +2", "s": "ins"}]}},
					{"id": "m.2", "k": "section", "p": {"head": [{"t": "lib/y.rs", "s": "path"}, {"t": " −3", "s": "del"}]}},
				]},
			]),
			&json!([]),
		);
		let receipt = chat.receipt.expect("the transcript records edits");
		assert_eq!(receipt.more, 1);
		assert_eq!(receipt.folders, [
			Folder { label: String::from("docs/"), added: 130, removed: 0 },
			Folder { label: String::from("src/"), added: 12, removed: 3 },
		]);
	}

	#[test]
	fn the_dock_says_what_it_asks_and_how_full_the_context_is() {
		let chat = read(
			&json!([
				{"id": "r1", "k": "col", "p": {"chatPart": "reply"}, "c": [
					{"id": "r1.t", "k": "md", "p": {"text": "First reply."}},
				]},
				{"id": "r2", "k": "col", "p": {"chatPart": "reply"}, "c": [
					{"id": "r2.t", "k": "md", "p": {"text": "\n## Draft is up.\nMore below."}},
				]},
			]),
			&json!([
				{"id": "ask", "k": "col", "p": {"composerPart": "composer", "ask": true}, "c": [
					{"id": "ask.q", "k": "text", "p": {"text": "Allow `git push -f`?"}},
				]},
				{"id": "ctx", "k": "meter", "p": {"role": "omp.composer.context", "value": 0.71}},
			]),
		);
		assert_eq!(chat.said.as_deref(), Some("Draft is up."));
		assert_eq!(chat.asks.as_deref(), Some("Allow `git push -f`?"));
		assert_eq!(chat.context, Some(0.71));
	}

	#[test]
	fn between_tool_calls_the_card_says_what_the_agent_did_last() {
		let reply = |c: Json| {
			read(&json!([{"id": "r", "k": "col", "p": {"chatPart": "reply"}, "c": c}]), &json!([]))
				.latest
		};
		let thought = json!({"id": "t", "k": "section", "p": {"chatPart": "thought", "head": "t.h"}, "c": [
			{"id": "t.h", "k": "text", "p": {"text": "Thinking"}},
			{"id": "t.b", "k": "md", "p": {"text": "First idea.\nCheck the scroll buffer"}},
		]});
		assert_eq!(
			reply(json!([thought])),
			Some(Latest::Thinking(String::from("Check the scroll buffer")))
		);
		let bash = tool("b", "bash", "done", json!({"title": "Bash", "target": "cargo test"}));
		assert_eq!(
			reply(json!([thought, bash])),
			Some(Latest::Tool {
				title:  String::from("Bash"),
				target: String::from("cargo test"),
				went:   Went::Well,
			})
		);
		let text = json!({"id": "w", "k": "md", "p": {"text": "Fixed it; the buffer"}});
		assert_eq!(
			reply(json!([bash, text])),
			Some(Latest::Writing(String::from("Fixed it; the buffer")))
		);
		let running = tool("r", "bash", "running", json!({"title": "Bash"}));
		assert_eq!(reply(json!([thought, running])), None, "a running tool says itself");
	}

	#[test]
	fn counts_read_diff_stats_and_written_files() {
		assert_eq!(counts("+8 −1", false), Some((8, 1)));
		assert_eq!(counts("+8", false), Some((8, 0)));
		assert_eq!(counts("-3", false), Some((0, 3)));
		assert_eq!(counts("130 lines", true), Some((130, 0)));
		assert_eq!(counts("130 lines", false), None, "a file read, not written");
		assert_eq!(counts("12 matches", true), None);
		assert_eq!(counts("", true), None);
	}

	#[test]
	fn timers_count_in_their_largest_units() {
		assert_eq!(timer(8_400), "8s");
		assert_eq!(timer(72_000), "1m 12s");
		assert_eq!(timer(3_725_000), "1h 02m");
		assert_eq!(timer(-5), "0s");
	}
}
