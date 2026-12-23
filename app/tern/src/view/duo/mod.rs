//! Two screens: Tern on a handheld that opens like a book on its side, the
//! agents' work on the upper screen and talking to them on the lower one,
//! without a keyboard.
//!
//! **Who shows what.** The window itself fills the upper screen, without
//! its tabs and bars ([`Tern::is_duo`]): one agent's chat, a wall of all of
//! them, or the diff of what one changed ([`upper`]). The lower screen is a
//! document of its own ([`lower`]) an extension opens beside the window
//! ([`Screens`]). It keeps no state: it draws the [`Feed`](feed::Feed) read
//! from the window and sends back what was touched ([`Act`]), both through
//! the [`Link`] the two documents share.
//!
//! **Talking.** Held, a trigger, the pad or an agent's key on the board
//! listens; let go, what was said goes out a moment later, until when it can
//! be taken back and fixed by voice ([`voice`]). Quick replies wait out the
//! same moment. Who hears it was settled when talk was pressed
//! ([`To`]): the agent shown, several of them, Carly, a new agent in a
//! folder, or the question an agent waits on, which a spoken yes, no or
//! option answers ([`answer`]): on a needs-you card, or on a sheet the
//! agent drew itself ([`sheet`]). An answer is for the question as it was
//! asked then ([`Asked`]) and no other: once that is gone, what was said
//! stays a draft.
//!
//! **Scenes** ([`Scene`]) stand side by side: the board, the agent, its
//! changes. L1 and R1 go from one to the next, Select to the board, Start to
//! a new agent.
//!
//! **The controller** ([`gamepad`]). L2 and R2 talk wherever you are. A, B,
//! X and Y press the button that carries their letter; without one, B goes
//! back to the agent and Y on to the next one waiting. The directional pad
//! moves among the answers, the board's keys, the folders or a draft's
//! words, else left and right to the agent beside this one and up and down
//! by a page. The sticks scroll the upper screen. Whatever else opens up
//! there, settings or a dialog, takes the pad, A and B as arrows, Return and
//! Escape ([`above`]).
//!
//! **Adding a computer.** While the Tailscale flow is open
//! ([`tailnet::is_open`]) it takes the pad: the step's buttons wear the
//! letters, the directional pad moves among its rows, and what it asks to be
//! typed (a password, an account's name) is typed on the upper screen, where
//! the field is ([`upper`]). Nobody types when Tailscale lets the device in.

mod answer;
mod feed;
mod lower;
mod sheet;
mod upper;
mod voice;
mod wave;

use std::{path::PathBuf, rc::Rc, sync::Arc};

use serde_json::{Value as Json, json};
use stencil_i18n::tr;
use stencil_math::Vec2;
use stencil_ui::{InputEvent, Modifiers, NodeId, ScrollPhase};
use stencil_window::{
	Doc as _, Driver, Extension, Shared, Wake,
	grammar::{Grammar, OnOff},
	system::{
		AppPhase, GamepadButton, GamepadEvent, Listen, SpeechAccess, SpeechEvent, SystemEvent,
	},
};
use tern_surface::review::{self, FileMap, InView};

use self::{
	feed::{Act, Does, Feed, Pad, Question, Whom},
	sheet::{Field, Heard, Page, Puts, Sheet, Takes},
	voice::{Do, Phase, Voice},
};
use super::{
	Tern, carly, defer, extrakeys, link, needs,
	park::digest::{Digest, Reads},
	phone, prefs,
	reactive::{self, Change, Reaction},
	services::Capability,
	stage, tailnet,
	touch::{self, Haptic},
};
use crate::{
	attention::{Answer, AskKind, Prompt},
	daemon::remote::pair::Link as PairLink,
	needs::{Item, Key, Outcome},
	plugins::ops::agents,
	session::hosts::{Host, HostId, HostState},
	settings::AgentPlacement,
};

/// The lower screen's `target` name.
const LOWER: &str = "lower";
/// How long a note says what just happened (ms).
const NOTE_MS: f64 = 2600.0;
/// How long an answer's outcome shows before the next agent waiting comes up
/// (ms).
const NEXT_MS: f64 = 900.0;
/// How long a sheet has to make room for an answer of one's own (ms).
const OWN_MS: f64 = 3000.0;
/// How often the times both screens tell are read again (ms).
const REFRESH_MS: f64 = 15_000.0;
/// How long a computer may be gone before the screens say so (ms): one that is
/// right back, as after the device slept, is not worth a word.
const BLIP_MS: f64 = 1_000.0;
/// How far a stick pushed all the way scrolls in a second (px).
const STICK_SPEED: f64 = 1600.0;
/// The share of the view a press of the directional pad scrolls by.
const PAGE: f32 = 0.8;

/// What the two screens show, side by side.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Grammar)]
pub enum Scene {
	/// Every agent: a wall of them above, a key for each below.
	#[op("board")]
	Board,
	/// One agent: its chat above, talk or its question below.
	#[default]
	#[op("talk")]
	Talk,
	/// What one agent changed: the diff above, a map of it below.
	#[op("changes")]
	Changes,
	/// A new agent: where it works, and what it is told.
	#[op("new")]
	New,
	/// How the two screens work, off the board.
	#[op("settings")]
	Settings,
}

impl Scene {
	/// The scenes L1 and R1 go through.
	const ROW: [Self; 3] = [Self::Board, Self::Talk, Self::Changes];

	/// Its `data-scene` value (`duo.css`, `duo-lower.css`).
	const fn key(self) -> &'static str {
		match self {
			Self::Board => "board",
			Self::Talk => "talk",
			Self::Changes => "changes",
			Self::New => "new",
			Self::Settings => "settings",
		}
	}

	/// Whether it stands before every agent rather than one.
	const fn overall(self) -> bool {
		matches!(self, Self::Board | Self::Settings)
	}
}

/// What the settings on the pad turn on and off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Setting {
	/// What was said goes out a moment after talk is let go.
	TalkSends,
	/// Both screens are used.
	BothScreens,
}

/// Who hears what is being said.
#[derive(Clone, Debug, PartialEq, Eq)]
enum To {
	/// These agents.
	Agents(Vec<u64>),
	/// The question an agent waits on.
	Ask(Asked),
	/// Carly.
	Carly,
	/// An agent to start in this folder.
	New(PathBuf),
}

/// A computer in use that does not answer.
#[derive(Clone, Copy, Debug)]
struct Lost {
	host:   HostId,
	/// Since when (document clock, ms).
	since:  f64,
	/// It was given up on, or has been gone for [`link::FAIL_MS`].
	failed: bool,
}

impl Lost {
	/// How long from `now` until the screens have more to say of it, or tell
	/// their times again (ms).
	fn turns(&self, now: f64) -> f64 {
		[BLIP_MS, link::FAIL_MS]
			.into_iter()
			.map(|after| self.since + after - now)
			.find(|&wait| wait > 0.0)
			.map_or(REFRESH_MS, |wait| wait.min(REFRESH_MS))
	}
}

/// A question as it was asked, which tells it from the agent's next one.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Asked {
	/// On its agent's needs-you card: what it says and how it is answered.
	Card(Key, String, Option<Prompt>),
	/// On a page of the sheet this agent drew.
	Sheet(u64, Page),
}

impl Asked {
	/// What agent `pane` asks now, but for a question put off.
	fn now(app: &Tern, pane: u64) -> Option<Self> {
		match feed::question(app, pane)? {
			Question::Sheet(sheet) => (!sheet.parked).then(|| Self::Sheet(pane, sheet.page())),
			Question::Card(item) => {
				Some(Self::Card(item.key, item.title.clone(), item.prompt.clone()))
			},
		}
	}

	/// Whose question it is.
	const fn pane(&self) -> u64 {
		match self {
			Self::Card(key, ..) => key.pane(),
			Self::Sheet(pane, _) => *pane,
		}
	}

	/// Whether its agent still asks it.
	fn stands(&self, app: &Tern) -> bool {
		Self::now(app, self.pane()).as_ref() == Some(self)
	}
}

/// An answer of one's own, said before its sheet made room for it.
struct Own {
	/// Whose sheet it is.
	pane:  u64,
	/// The page it answers.
	page:  Page,
	words: String,
	/// How long it waits (document clock, ms).
	until: f64,
}

/// The lines in view a message is about.
#[derive(Clone, Debug, PartialEq, Eq)]
struct About {
	path:  String,
	lines: Option<(u32, u32)>,
	/// Those lines, as a patch reads them.
	text:  String,
}

impl About {
	/// The file's name and the lines (`app.rs 120–138`).
	fn label(&self) -> String {
		let name = self.path.rsplit('/').next().unwrap_or(&self.path);
		match self.lines {
			Some((from, to)) if from != to => format!("{name} {from}–{to}"),
			Some((line, _)) => format!("{name} {line}"),
			None => name.to_owned(),
		}
	}

	/// `said` with the lines before it, as the agent reads it.
	fn quote(&self, said: &str) -> String {
		let at = match self.lines {
			Some((from, to)) => format!("{}:{from}-{to}", self.path),
			None => self.path.clone(),
		};
		format!("{said}\n\n{at}\n```diff\n{}\n```", self.text)
	}
}

/// What the two screens share.
#[derive(Default)]
struct Link {
	/// What the lower screen shows.
	feed:  Rc<Feed>,
	/// How loud the microphone hears (0 to 1).
	level: f32,
	/// What was touched on the lower screen, for the window to carry out.
	acts:  Vec<Act>,
}

/// The window's side of the two screens.
pub struct Duo {
	link:              Shared<Link>,
	/// The device has a second screen.
	pub(super) second: bool,
	/// A scenario asked for both ([`Script`]).
	forced:            bool,
	on:                bool,
	scene:             Scene,
	/// There is no agent, so a new one is what shows.
	alone:             bool,
	/// The agent or Carly's block shown.
	agent:             Option<u64>,
	voice:             Voice,
	/// Who hears what is being said.
	to:                To,
	about:             Option<About>,
	/// The agent whose sheet was touched last, while it still asks.
	asked:             Option<u64>,
	own:               Option<Own>,
	/// The question the pad asks, and since when it takes an answer (document
	/// clock, ms; [`feed::read`]).
	asking:            Option<Asked>,
	armed:             f64,
	/// The computer in use, while it does not answer.
	lost:              Option<Lost>,
	/// The app is off screen, where no frame comes for what would go out a
	/// moment later.
	away:              bool,
	/// The trigger holding talk down.
	trigger:           Option<GamepadButton>,
	/// What the device can do to listen, once it said.
	access:            Option<SpeechAccess>,
	/// Where the directional pad stands among what it moves over.
	cursor:            Option<usize>,
	/// A controller is in use.
	letters:           bool,
	/// Where a stick stands, and since when it scrolled (document clock,
	/// ms).
	stick:             Vec2,
	scrolled:          f64,
	/// What just happened, and whether it went well.
	note:              Option<(bool, String)>,
	/// The new agent's folder, among [`feed::folders`].
	folder:            usize,
	/// The clipboard is to be read for a pairing link.
	pastes:            bool,
	/// The Tailscale flow's step last drawn, and whether it listed rows.
	step:              Option<(tailnet::Kind, bool)>,
	/// The computer to pair with, once the user agrees.
	pairs:             Option<PairLink>,
	/// The changed files, and what of them is in view.
	files:             Arc<[FileMap]>,
	view:              Option<InView>,
	/// Whose changes they are, and how many times they were read.
	reviewed:          Option<(u64, stencil_term::surface::EpochId)>,
	/// The chats read, and what each agent is up to, in the roster's order.
	reads:             Reads,
	tiles:             Vec<Digest>,
	/// `.du`, the upper screen's own views.
	top:               NodeId,
}

impl Default for Duo {
	fn default() -> Self {
		Self {
			link:     Shared::new(Link::default()),
			second:   false,
			forced:   false,
			on:       false,
			scene:    Scene::Talk,
			alone:    false,
			agent:    None,
			voice:    Voice::default(),
			to:       To::Agents(Vec::new()),
			about:    None,
			asked:    None,
			own:      None,
			asking:   None,
			armed:    0.0,
			lost:     None,
			away:     false,
			trigger:  None,
			access:   None,
			cursor:   None,
			letters:  false,
			stick:    Vec2::ZERO,
			scrolled: 0.0,
			note:     None,
			folder:   0,
			pastes:   false,
			step:     None,
			pairs:    None,
			files:    Arc::default(),
			view:     None,
			reviewed: None,
			reads:    Reads::default(),
			tiles:    Vec::new(),
			top:      NodeId::default(),
		}
	}
}

impl Duo {
	/// Whether both screens are used ([`Tern::is_duo`]).
	pub const fn on(&self) -> bool {
		self.on
	}
}

// ------------------------------------------------------------ on and off

/// Keeps both screens up to date with the window.
struct Hub;

impl Reaction for Hub {
	type Props = ();

	const PHASE: reactive::Phase = reactive::Phase::Effects;
	const SCREENS: bool = true;

	fn react(app: &mut Tern, _: NodeId, (): &(), _: Change) {
		show(app);
	}
}

/// Mounts the upper screen's views and listens to the lower one's.
pub(in crate::view) fn install(app: &mut Tern) {
	app.duo.top = upper::mount(app);
	let top = app.duo.top;
	reactive::install::<Hub>(&mut app.ui, top, ());
	app.subscribe_tracked(top, &[Capability::Duo], carry);
}

/// Wakes the window with `wake` for what the lower screen sends.
pub fn attach(app: &Tern, wake: Wake) {
	app.duo.link.watch(wake);
}

/// The window's turn with its `host`: whether there is a second screen, and
/// the clipboard when a pairing link is to be read from it.
pub fn turn(app: &mut Tern, host: &stencil_window::Host) {
	#[cfg(target_os = "android")]
	{
		let second = host.second_screen().is_some();
		if std::mem::replace(&mut app.duo.second, second) != second {
			app.render();
		}
	}
	if std::mem::take(&mut app.duo.pastes) {
		let text = host.clipboard_text().unwrap_or_default();
		if !super::pair::open_url(app, text.trim()) {
			note(app, false, tr!("duo.note.no_link"));
			show(app);
		}
	}
}

/// Whether there are two screens to use, whatever the setting says.
pub const fn possible(app: &Tern) -> bool {
	app.duo.second || app.duo.forced
}

/// Asks below whether to pair with the computer `link` names.
pub fn pair(app: &mut Tern, link: PairLink) {
	app.duo.pairs = Some(link);
	app.duo.cursor = None;
	app.render();
}

/// Whether something of the window's own is open over the agent, settings, a
/// list or a dialog. It is used where it is, and closed from below.
fn above(app: &Tern) -> bool {
	let dialog = app
		.ui
		.modal_root()
		.is_some_and(|root| app.ui.closest(root, ".tn-pane").is_none());
	dialog || prefs::is_open(app) || stage::overlay_holds_keys(app)
}

/// Turns the two screens on or off as the device, the setting and a scenario
/// call for it, and keeps an agent in front. Runs before the views sync.
pub fn apply(app: &mut Tern) {
	let wanted =
		!app.is_quick() && (app.duo.forced || (app.duo.second && app.session.settings.both_screens));
	if wanted != app.duo.on {
		tracing::debug!(on = wanted, "two screens");
		app.duo.on = wanted;
		app.system.set_system_bars(!wanted);
		if wanted {
			app.system.check_speech();
		} else {
			leave(app);
		}
	}
	if !app.duo.on {
		return;
	}
	// The flow takes the pad, and there is nobody to talk to.
	if tailnet::is_open(app) && app.duo.voice.listens() {
		let what = app.duo.voice.hold();
		carry_out(app, what);
	}
	let s = &app.session;
	let holds = |id: u64| feed::roster(s).any(|p| p.id == id);
	let focus = s.focus_id();
	if let Some(id) = focus.filter(|&id| holds(id)) {
		if app.duo.agent != Some(id) {
			app.duo.agent = Some(id);
			app.duo.cursor = None;
		}
	} else if app.duo.agent.is_none_or(|id| !holds(id)) {
		// Its block is gone, or there was none yet: another takes its place.
		let seen = app.agents_seen.iter().copied().find(|&id| holds(id));
		let first = next(app)
			.or(seen)
			.or_else(|| feed::roster(&app.session).next().map(|p| p.id));
		app.duo.agent = first;
		app.duo.cursor = None;
		if let Some(id) = first {
			app.session.focus(id);
		}
	}
	// With nobody to show, what there is to do is start someone.
	if app.duo.agent.is_none() {
		app.duo.alone |= app.duo.scene != Scene::New;
		app.duo.scene = Scene::New;
	} else if std::mem::take(&mut app.duo.alone) && app.duo.scene == Scene::New {
		app.duo.scene = Scene::Talk;
	}
}

/// The screens come apart: nothing listens any more and the window is its
/// own again. What was said is a draft when they are back.
fn leave(app: &mut Tern) {
	let what = app.duo.voice.hold();
	carry_out(app, what);
	close_review(app);
	app.duo.scene = Scene::Talk;
	app.duo.asked = None;
	app.duo.own = None;
	app.duo.pairs = None;
	app.duo.trigger = None;
	app.duo.stick = Vec2::ZERO;
	app.duo.lost = None;
	app.duo.reads.clear();
	upper::render(app, &Feed::default());
}

/// Opens the lower screen's document beside the window while both are used,
/// and closes it after.
#[derive(Default)]
pub struct Screens {
	open: bool,
}

impl<D: 'static> Extension<D> for Screens {
	fn serve(&mut self, driver: &mut dyn Driver) -> bool {
		let mut link = None;
		driver.synced_all(&mut |mut synced| {
			if let Some(app) = synced.doc.any().downcast_mut::<Tern>()
				&& app.duo.on
			{
				link = Some(app.duo.link.clone());
			}
		});
		match link {
			Some(link) if !self.open => {
				let opening = lower::opening(link);
				self.open = driver
					.open(opening)
					.inspect_err(|error| tracing::warn!(error, "no window on the lower screen"))
					.is_ok();
			},
			None if std::mem::take(&mut self.open) => driver.close(LOWER),
			_ => {},
		}
		false
	}
}

// ------------------------------------------------------------ showing

/// Brings both screens up to date.
fn show(app: &mut Tern) {
	if !app.duo.on {
		return;
	}
	review(app);
	sheets(app);
	lose(app);
	let feed = feed::read(app);
	upper::render(app, &feed);
	if *app.duo.link.borrow().feed != feed {
		app.duo.link.update(|link| link.feed = Rc::new(feed));
	}
	// The times told pass without anything else happening, as does how long a
	// computer is gone.
	let now = app.ui.now;
	let wait = app.duo.lost.map_or(REFRESH_MS, |lost| lost.turns(now));
	let top = app.duo.top;
	app.ui
		.debounce(top, wait, |doc| super::defer_tracked(doc, show));
}

/// The computer the scene is about, when it is another one: the shown agent's,
/// or where a new one would work.
fn used(app: &Tern) -> Option<&Host> {
	let s = &app.session;
	match app.duo.agent.filter(|_| app.duo.scene != Scene::New) {
		Some(pane) => s.remote_host_of(pane),
		None => s.host(s.current_host()).filter(|host| !host.is_local()),
	}
}

/// Notes the computer in use while it does not answer. Once it is given up on
/// nothing listens for it any more.
fn lose(app: &mut Tern) {
	let now = app.ui.now;
	let Some(host) = used(app).filter(|host| host.link.state != HostState::Connected) else {
		app.duo.lost = None;
		return;
	};
	let (host, gone) = (host.id, host.link.failed());
	let before = app.duo.lost.filter(|lost| lost.host == host);
	let since = before.map_or(now, |lost| lost.since);
	let failed = gone || now - since >= link::FAIL_MS;
	app.duo.lost = Some(Lost { host, since, failed });
	if failed && !before.is_some_and(|lost| lost.failed) {
		touch::haptic(app, Haptic::Error);
		if app.duo.voice.listens() && absent(app, &app.duo.to).is_some() {
			let what = app.duo.voice.hold();
			carry_out(app, what);
		}
	}
}

/// What to say when `host` does not answer.
fn silent(host: &Host) -> Option<String> {
	(host.link.state != HostState::Connected)
		.then(|| tr!("duo.note.away", name = host.name.as_str()))
}

/// What to say when agent `pane` can be told nothing, its computer not
/// answering. What was sent would wait in the link, and land on whatever the
/// agent asks by the time it is back.
fn away(app: &Tern, pane: u64) -> Option<String> {
	app.session.remote_host_of(pane).and_then(silent)
}

/// The same for whoever `to` is, when nobody of them can be told anything.
fn absent(app: &Tern, to: &To) -> Option<String> {
	match to {
		To::Agents(panes) => {
			let mut why = panes.iter().map(|&pane| away(app, pane));
			why.next()?.filter(|_| why.all(|why| why.is_some()))
		},
		To::Ask(asked) => away(app, asked.pane()),
		To::Carly => None,
		To::New(_) => {
			let s = &app.session;
			let host = s.host(s.current_host()).filter(|host| !host.is_local());
			host.and_then(silent)
		},
	}
}

/// Whether a touch meant for agent `pane` is refused, its computer not
/// answering, which it says.
fn refuses(app: &mut Tern, pane: u64) -> bool {
	let Some(why) = away(app, pane) else {
		return false;
	};
	note(app, false, why);
	show(app);
	true
}

/// Says what just happened, and whether it went `well`, for a moment.
fn note(app: &mut Tern, well: bool, text: impl Into<String>) {
	app.duo.note = Some((well, text.into()));
	let haptic = if well {
		Haptic::Success
	} else {
		Haptic::Warning
	};
	touch::haptic(app, haptic);
	let top = app.duo.top;
	app.ui.debounce(top, NOTE_MS, |doc| {
		super::defer_tracked(doc, |app| {
			app.duo.note = None;
			show(app);
		});
	});
}

/// The frame laid the diff out: the map follows where it scrolled.
pub fn fit(app: &mut Tern) {
	if app.duo.on && app.duo.scene == Scene::Changes && in_view(app) != app.duo.view {
		show(app);
	}
}

/// Scrolls on while a stick is out; whether it is.
pub fn tick(app: &mut Tern) -> bool {
	let now = app.ui.now;
	let since = std::mem::replace(&mut app.duo.scrolled, now);
	if !app.duo.on || app.duo.stick == Vec2::ZERO {
		return false;
	}
	#[expect(clippy::cast_possible_truncation, reason = "a few pixels")]
	let reach = ((now - since).clamp(0.0, 50.0) / 1000.0 * STICK_SPEED) as f32;
	// Gentle near its rest, for a line at a time.
	let by = app.duo.stick * app.duo.stick.abs() * reach;
	scroll(app, by, true);
	true
}

/// Scrolls the shown agent's block by `by` px, at once when `precise`.
fn scroll(app: &mut Tern, by: Vec2, precise: bool) {
	let Some(root) = app.duo.agent.and_then(|id| app.stage.pane_root(id)) else {
		return;
	};
	let at = app.ui.rect_now(root).raw().center();
	app.ui().handle_input(InputEvent::Wheel {
		x: at.x,
		y: at.y,
		dx: by.x,
		dy: by.y,
		precise,
		phase: ScrollPhase::None,
		momentum: ScrollPhase::None,
		mods: Modifiers::default(),
	});
	app.stage.reclaim_terms(&mut app.session);
	app.drain_deferred();
}

/// Scrolls the shown agent's block by most of a view, `down` or up.
fn page(app: &mut Tern, down: bool) {
	let Some(root) = app.duo.agent.and_then(|id| app.stage.pane_root(id)) else {
		return;
	};
	let height = app.ui.rect_now(root).raw().h * PAGE;
	scroll(app, Vec2::new(0.0, if down { height } else { -height }), false);
}

// ------------------------------------------------------------ the diff

/// Keeps the shown agent's changes open over its chat while their scene
/// shows, read again as it changes more.
fn review(app: &mut Tern) {
	let Some(pane) = app.duo.agent.filter(|_| app.duo.scene == Scene::Changes) else {
		return close_review(app);
	};
	if app.duo.reviewed.is_some_and(|(shown, _)| shown != pane) {
		close_review(app);
	}
	let Tern { ui, session, stage, duo, .. } = app;
	let Some((p, term)) = session.pane(pane).and_then(|p| Some((p, p.term.as_ref()?))) else {
		return;
	};
	let Some(doc) = term.screen().surfaces().live().map(|surface| surface.doc()) else {
		return;
	};
	let Some(view) = stage
		.surfaces_only_mut(pane)
		.and_then(|views| views.live_mut(term))
	else {
		return;
	};
	let epoch = doc.epoch();
	if duo.reviewed != Some((pane, epoch)) {
		let dir = p.dir.path.to_str().unwrap_or_default();
		let files = review::files(doc, dir);
		if !view.reviewing() || files != *duo.files {
			view.review_open(ui, doc, dir);
		}
		duo.files = files.into();
		duo.reviewed = Some((pane, epoch));
	}
	duo.view = view.review_in_view(ui);
}

/// What of the diff is in view.
fn in_view(app: &Tern) -> Option<InView> {
	let (pane, _) = app.duo.reviewed?;
	let term = app.session.pane(pane)?.term.as_ref()?;
	app.stage
		.surfaces(pane)?
		.live(term)?
		.review_in_view(&app.ui)
}

/// Runs `with` on the view of the diff under way.
fn with_review(
	app: &mut Tern,
	with: impl FnOnce(&mut tern_surface::View, &mut stencil_ui::Document),
) {
	let Tern { ui, session, stage, duo, .. } = app;
	let Some((pane, _)) = duo.reviewed else {
		return;
	};
	if let Some(term) = session.pane(pane).and_then(|p| p.term.as_ref())
		&& let Some(view) = stage
			.surfaces_only_mut(pane)
			.and_then(|views| views.live_mut(term))
	{
		with(view, ui);
	}
}

fn close_review(app: &mut Tern) {
	with_review(app, |view, ui| view.review_close(ui));
	app.duo.reviewed = None;
	app.duo.files = Arc::default();
	app.duo.view = None;
}

/// Scrolls the diff to the next change after the view, or the one before
/// it, on into the next file or the last.
fn step(app: &mut Tern, forward: bool) {
	let Some(view) = &app.duo.view else {
		return;
	};
	let files = &app.duo.files;
	let Some(file) = files.get(view.file) else {
		return;
	};
	// Where each change starts, as a share of its file.
	let total: u32 = file.runs.iter().map(|run| run.lines).sum();
	let mut at = 0;
	let mut last = review::RunKind::Context;
	let mut starts = Vec::new();
	for run in &file.runs {
		let changed = |kind| matches!(kind, review::RunKind::Added | review::RunKind::Removed);
		if changed(run.kind) && !changed(last) {
			starts.push(at as f32 / total.max(1) as f32);
		}
		last = run.kind;
		at += run.lines;
	}
	// A line of slack: the view rests on the change it was sent to.
	let slack = 1.0 / total.max(1) as f32;
	let target = if forward {
		starts
			.iter()
			.copied()
			.find(|&start| start > view.from + slack)
	} else {
		starts
			.iter()
			.rev()
			.copied()
			.find(|&start| start < view.from - slack)
	};
	let to = match target {
		Some(start) => Some((view.file, start)),
		None if forward => (view.file + 1 < files.len()).then_some((view.file + 1, 0.0)),
		None => view.file.checked_sub(1).map(|file| (file, 0.0)),
	};
	if let Some((file, at)) = to {
		seek(app, file, at);
	}
}

fn seek(app: &mut Tern, file: usize, at: f32) {
	with_review(app, |view, ui| view.review_seek(ui, file, at));
	show(app);
}

// ------------------------------------------------------------ what is touched

/// Carries out what was touched on the lower screen.
fn carry(app: &mut Tern) {
	let acts = std::mem::take(&mut app.duo.link.borrow_mut().acts);
	if app.duo.on {
		for act in acts {
			act_on(app, act);
		}
	}
}

fn act_on(app: &mut Tern, act: Act) {
	match act {
		Act::Press(whom) => press(app, whom),
		Act::Release => {
			let now = app.ui.now;
			let what = app.duo.voice.release(now);
			carry_out(app, what);
		},
		Act::Lock => {
			app.duo.voice.lock();
			touch::haptic(app, Haptic::Medium);
			show(app);
		},
		Act::Cancel => {
			let what = app.duo.voice.cancel();
			carry_out(app, what);
		},
		Act::Also(pane) => {
			// Said to several, it is a message, no answer to the question of one.
			let mut panes = match &app.duo.to {
				To::Agents(panes) => panes.clone(),
				To::Ask(asked) => vec![asked.pane()],
				To::Carly | To::New(_) => return,
			};
			if !panes.contains(&pane) {
				panes.push(pane);
				app.duo.to = To::Agents(panes);
				touch::haptic(app, Haptic::Selection);
				show(app);
			}
		},
		Act::TakeBack => {
			if app.duo.voice.take_back() {
				touch::haptic(app, Haptic::Light);
				show(app);
			}
		},
		Act::Send => {
			let what = app.duo.voice.send();
			carry_out(app, what);
		},
		Act::Discard => {
			let what = app.duo.voice.discard();
			carry_out(app, what);
		},
		Act::Pick(word) => {
			app.duo.voice.pick(word);
			touch::haptic(app, Haptic::Selection);
			show(app);
		},
		Act::Again(word) => {
			if !app.duo.voice.picked().contains(&word) {
				app.duo.voice.pick(word);
			}
			press(app, Whom::Here);
		},
		Act::Cut => {
			app.duo.voice.cut();
			show(app);
		},
		Act::Choose(other) => {
			app.duo.voice.choose(other);
			show(app);
		},
		Act::Say(text) => say(app, text),
		// It just landed: this was meant for what stood there before.
		Act::Reply(..) | Act::Click(_) if app.ui.now < app.duo.armed => {},
		Act::Reply(key, act) => {
			// Its code or link taken, a sign-in still waits.
			if matches!(act, needs::Act::Answer(_) | needs::Act::SendReturn) {
				if refuses(app, key.pane()) {
					return;
				}
				withdraw(app, key.pane(), false);
			}
			reply(app, key, act);
		},
		Act::Click(events) => {
			if let Some(pane) = app.duo.agent
				&& !refuses(app, pane)
			{
				let (more, many) = match feed::question(app, pane) {
					Some(Question::Sheet(sheet)) => {
						(sheet.fields.len() > 1, sheet.fields.iter().any(Field::takes_many))
					},
					_ => (false, false),
				};
				// To a list where several can be picked, what is said adds. A
				// page that asks for more may have been told something else.
				if more || !many {
					withdraw(app, pane, more);
				}
				click(app, pane, &events);
				touch::haptic(app, Haptic::Selection);
				show(app);
			}
		},
		Act::Stop => stop(app),
		Act::Next => {
			if let Some(pane) = next(app) {
				choose(app, pane);
			}
		},
		Act::Show(pane) => choose(app, pane),
		Act::Carly => {
			carly::block::open(app);
			app.duo.agent = app.session.focus_id();
			go(app, Scene::Talk);
			app.render();
		},
		Act::Go(scene) => go(app, scene),
		Act::Folder(folder) => {
			app.duo.folder = folder;
			readdress(app);
			show(app);
		},
		Act::Seek(file, at) => seek(app, file, at),
		Act::Setup => app.system.request_speech(),
		Act::Set(setting) => {
			let settings = &mut app.session.settings;
			let on = match setting {
				Setting::TalkSends => &mut settings.talk_sends,
				Setting::BothScreens => &mut settings.both_screens,
			};
			*on = !*on;
			app.session.save_settings();
			touch::haptic(app, Haptic::Selection);
			app.render();
		},
		Act::Open(command) => {
			command.run(app);
			app.render();
		},
		Act::Close => {
			extrakeys::press_key(app, stencil_ui::Key::Escape);
			app.drain_deferred();
			// Escape first clears a search or steps back in a list.
			prefs::close(app);
			app.render();
		},
		Act::Paste => {
			app.duo.pastes = true;
			let now = app.ui.now;
			app.ui.wake_at(now);
		},
		Act::Reconnect => reconnect(app),
		Act::Tailnet => {
			tailnet::open(app);
			app.duo.cursor = None;
			app.render();
		},
		Act::Step(does) => flow(app, does),
		Act::Computer(row, drawn) => {
			touch::haptic(app, Haptic::Selection);
			app.duo.cursor = None;
			tailnet::pick_drawn(app, row, drawn.as_ref());
			app.render();
		},
		Act::Pair(agreed) => {
			let link = app.duo.pairs.take();
			if let Some(link) = link.filter(|_| agreed) {
				super::pair::pair(app, &link);
			}
			app.render();
		},
	}
}

/// Presses `does` on the Tailscale flow's step. A field's text is on the
/// upper screen; a pairing link is taken as the pad's own paste takes it.
fn flow(app: &mut Tern, does: tailnet::Does) {
	app.duo.cursor = None;
	match does {
		tailnet::Does::Link => {
			tailnet::close(app);
			act_on(app, Act::Paste);
		},
		tailnet::Does::Submit => {
			let text = upper::typed(app);
			tailnet::press(app, does, text);
		},
		_ => tailnet::press(app, does, None),
	}
	app.render();
}

/// Goes to `scene`.
fn go(app: &mut Tern, scene: Scene) {
	if app.duo.scene == scene {
		return;
	}
	if scene == Scene::New {
		app.duo.folder = 0;
	}
	app.duo.scene = scene;
	app.duo.cursor = None;
	readdress(app);
	app.render();
}

/// Shows agent `pane`.
fn choose(app: &mut Tern, pane: u64) {
	app.duo.agent = Some(pane);
	app.duo.cursor = None;
	if app.duo.scene != Scene::Changes {
		app.duo.scene = Scene::Talk;
	}
	readdress(app);
	app.session.focus(pane);
	app.render();
}

/// A message taken back goes to whoever the upper screen shows now, the
/// agent or a new one.
fn readdress(app: &mut Tern) {
	if app.duo.voice.phase() != Phase::Draft || app.duo.scene.overall() {
		return;
	}
	if let Some(to) = hearer(app, Whom::Here).filter(|to| *to != app.duo.to) {
		app.duo.about = None;
		app.duo.to = to;
	}
}

/// The agent waiting longest on an answer, besides the one shown; after
/// those, one whose question is up without its program saying it waits.
fn next(app: &Tern) -> Option<u64> {
	let mut others = feed::roster(&app.session)
		.map(|p| p.id)
		.filter(|pane| app.duo.agent != Some(*pane) && away(app, *pane).is_none());
	let model = &app.needs.model;
	others
		.clone()
		.filter_map(|pane| model.item(Key::Waits(pane)))
		.filter(|item| item.answered.is_none())
		.min_by(|a, b| a.since.total_cmp(&b.since))
		.map(|item| item.key.pane())
		.or_else(|| others.find(|pane| feed::asks(app, *pane).is_some()))
}

/// Interrupts the shown agent.
fn stop(app: &mut Tern) {
	let Some(pane) = app.duo.agent else {
		return;
	};
	if refuses(app, pane) {
		return;
	}
	match agents::interrupt(app, pane) {
		Ok(()) => note(app, true, tr!("duo.note.stopped")),
		Err(error) => note(app, false, error),
	}
	app.render();
}

// ------------------------------------------------------------ talking

/// Who hears what is said to block `pane`: the question it waits on, Carly
/// in hers, else its agent.
fn hears(app: &Tern, pane: u64) -> To {
	if app.session.pane(pane).is_some_and(|p| p.is_carly()) {
		return To::Carly;
	}
	Asked::now(app, pane).map_or_else(|| To::Agents(vec![pane]), To::Ask)
}

/// Who hears what is said to `whom` in the scene shown; `None` with nobody
/// there.
fn hearer(app: &Tern, whom: Whom) -> Option<To> {
	let everyone = || {
		feed::roster(&app.session)
			.filter(|p| p.is_agent() && !agents::exited(p))
			.map(|p| p.id)
	};
	match (whom, app.duo.scene) {
		(Whom::Agent(pane), _) => Some(hears(app, pane)),
		(Whom::Everyone, _) => {
			Some(To::Agents(everyone().collect())).filter(|to| *to != To::Agents(Vec::new()))
		},
		(Whom::Here, Scene::New) => {
			let folder = feed::folders(app)
				.into_iter()
				.find(|folder| folder.picked)?;
			Some(To::New(folder.path))
		},
		(Whom::Here, Scene::Board) => {
			let pane = app
				.duo
				.cursor
				.and_then(|at| feed::roster(&app.session).nth(at))
				.map(|p| p.id)
				.or(app.duo.agent)?;
			Some(hears(app, pane))
		},
		(Whom::Here, _) => Some(hears(app, app.duo.agent?)),
	}
}

/// Connects again to the computer that did not answer.
fn reconnect(app: &mut Tern) {
	let Some(lost) = &mut app.duo.lost else {
		return link::cold_retry(app);
	};
	// It has as long again to answer.
	(lost.since, lost.failed) = (app.ui.now - BLIP_MS, false);
	let host = lost.host;
	touch::haptic(app, Haptic::Light);
	app.session.retry_host(host);
	app.render();
}

/// Talk is pressed, to `whom`.
fn press(app: &mut Tern, whom: Whom) {
	// The flow has the pad, and there is nobody to talk to; nor is there
	// where it is about a computer to connect to. What is under way there can
	// still be finished.
	let nobody = matches!(app.duo.link.borrow().feed.pad, Pad::Connect(_) | Pad::Returns(_));
	if tailnet::is_open(app) || nobody && !app.duo.voice.listens() {
		return;
	}
	if app
		.duo
		.access
		.is_some_and(|access| access != SpeechAccess::Ready)
	{
		app.system.check_speech();
		app.system.request_speech();
		touch::haptic(app, Haptic::Warning);
		return;
	}
	let phase = app.duo.voice.phase();
	if !app.duo.voice.drafts() && !matches!(phase, Phase::Listening { .. }) {
		let Some(to) = hearer(app, whom) else {
			// Nobody to talk to yet: a new agent.
			return go(app, Scene::New);
		};
		// Said to someone else, the last message is on its own from here,
		// unless it waits to be sent by hand once its last words settled.
		if phase != Phase::Idle && to != app.duo.to {
			if !app.session.settings.talk_sends {
				return touch::haptic(app, Haptic::Warning);
			}
			let sent = app.duo.voice.hand_over();
			carry_out(app, sent);
			if app.duo.voice.phase() != Phase::Idle {
				// Nobody took it: it is a draft, which this was not meant for.
				return;
			}
		}
		if app.duo.voice.phase() == Phase::Idle {
			app.duo.about = about(app, &to);
			app.duo.to = to;
		}
	}
	let now = app.ui.now;
	let what = app.duo.voice.press(now);
	carry_out(app, Some(what));
}

/// The lines in view, for a message to `to` while the diff shows.
fn about(app: &Tern, to: &To) -> Option<About> {
	if app.duo.scene != Scene::Changes || !matches!(to, To::Agents(_)) {
		return None;
	}
	let view = in_view(app)?;
	let path = app.duo.files.get(view.file)?.path.clone();
	Some(About { path, lines: view.lines, text: view.text })
}

/// Sends `text`, written ahead, as if it had just been said here; not while
/// something is being said, or waits to be sent by hand.
fn say(app: &mut Tern, text: String) {
	if matches!(app.duo.voice.phase(), Phase::Leaving(_)) {
		// The last message is on its own from here.
		let sent = app.duo.voice.hand_over();
		carry_out(app, sent);
	}
	if app.duo.voice.phase() != Phase::Idle {
		return;
	}
	let Some(to) = hearer(app, Whom::Here) else {
		return;
	};
	app.duo.about = about(app, &to);
	app.duo.to = to;
	let now = app.ui.now;
	app.duo.voice.leave(text, now);
	carry_out(app, None);
}

/// Does what `voice` asks for, and wakes for what it does next by itself.
fn carry_out(app: &mut Tern, what: Option<Do>) {
	match what {
		Some(Do::Listen) => app
			.system
			.listen(Listen { language: None, phrases: phrases(app) }),
		Some(Do::Settle) => {
			app.system.stop_listening(true);
			touch::haptic(app, Haptic::Light);
		},
		Some(Do::Hush) => {
			app.system.stop_listening(false);
			touch::haptic(app, Haptic::Rigid);
		},
		Some(Do::Send(text)) => {
			deliver(app, text);
			return app.render();
		},
		Some(Do::Unheard(error)) => {
			use stencil_window::system::SpeechError as E;
			let why = match error {
				None => tr!("duo.note.nothing_heard").into_owned(),
				Some(E::Network) => tr!("duo.note.needs_network").into_owned(),
				Some(E::Language) => tr!("duo.note.unknown_language").into_owned(),
				Some(E::Access) => {
					app.system.check_speech();
					tr!("duo.note.not_set_up").into_owned()
				},
				Some(E::Failed(why)) => tr!("duo.note.speech_failed", why = why.as_str()),
			};
			note(app, false, why);
		},
		None => {},
	}
	if !app.duo.voice.listens() {
		app.duo.link.borrow_mut().level = 0.0;
	}
	if let Some(due) = app.duo.voice.due() {
		let (top, now) = (app.duo.top, app.ui.now);
		app.ui.debounce(top, due - now, |doc| {
			super::defer_tracked(doc, |app| {
				let now = app.ui.now;
				if let Some(send) = app.duo.voice.tick(now) {
					carry_out(app, Some(send));
				}
			});
		});
	}
	show(app);
}

/// Names likely to be said, which a recognizer would take for words that
/// sound alike: the agents, their folders and the files they changed.
fn phrases(app: &Tern) -> Vec<String> {
	let mut names = vec!["omp".to_owned(), "Carly".to_owned()];
	let mut add = |name: &str| {
		if !name.is_empty() && !names.iter().any(|known| known == name) {
			names.push(name.to_owned());
		}
	};
	for p in feed::roster(&app.session) {
		if let Some(mark) = p.mark() {
			add(mark.code);
		}
		if let Some(folder) = p.dir.path.file_name() {
			add(&folder.to_string_lossy());
		}
	}
	for file in app.duo.files.iter() {
		add(file.path.rsplit('/').next().unwrap_or_default());
	}
	names
}

/// What the system says about speech, and the app coming back into view:
/// whether it was this module's.
pub fn heard(app: &mut Tern, event: &SystemEvent) -> bool {
	match event {
		SystemEvent::SpeechAccess(access) => {
			app.duo.access = Some(*access);
			show(app);
		},
		SystemEvent::Speech(SpeechEvent::Level(level)) => {
			let level = f32::from(*level) / 100.0;
			app.duo.link.update(|link| link.level = level);
			upper::level(app, level);
		},
		SystemEvent::Speech(speech) => {
			if *speech == SpeechEvent::Listening {
				touch::haptic(app, Haptic::Medium);
			}
			let now = app.ui.now;
			let mut what = app.duo.voice.hear(speech, now);
			if !app.session.settings.talk_sends {
				app.duo.voice.take_back();
			}
			if app.duo.away {
				what = what.or_else(|| app.duo.voice.tick(f64::INFINITY));
			}
			carry_out(app, what);
		},
		SystemEvent::AppPhase(phase) => {
			app.duo.away = *phase == AppPhase::Background;
			// Nobody is there to take it back, and its moment would only come
			// with the next frame.
			if app.duo.away
				&& let Some(sent) = app.duo.voice.tick(f64::INFINITY)
			{
				carry_out(app, Some(sent));
			}
			if app.duo.on && *phase == AppPhase::Active {
				// The user may be back from giving what was missing.
				app.system.check_speech();
				// A computer that went meanwhile has as long as ever to answer.
				let gone = |lost: &Lost| {
					let host = app.session.host(lost.host);
					host.is_some_and(|host| host.link.failed())
				};
				app.duo.lost = app.duo.lost.filter(gone);
			}
			return false;
		},
		_ => return false,
	}
	true
}

// ------------------------------------------------------------ delivering

/// Sends `said` to whoever it was said to.
fn deliver(app: &mut Tern, said: String) {
	let to = std::mem::replace(&mut app.duo.to, To::Agents(Vec::new()));
	let about = app.duo.about.take();
	let absent = absent(app, &to);
	if absent.is_none()
		&& let To::Ask(asked) = &to
		&& !asked.stands(app)
	{
		app.duo.voice.draft(said);
		app.duo.to = To::Agents(vec![asked.pane()]);
		return note(app, false, tr!("duo.note.question_gone"));
	}
	let refused = match &to {
		_ if absent.is_some() => absent,
		To::Agents(panes) => {
			let prompt = about
				.as_ref()
				.map_or_else(|| said.clone(), |about| about.quote(&said));
			tell(app, panes, &prompt)
		},
		To::Ask(Asked::Card(key, ..)) => answer(app, *key, &said),
		To::Ask(Asked::Sheet(pane, _)) => fill(app, *pane, &said),
		To::Carly => {
			carly::send(app, said.clone(), Vec::new(), None);
			None
		},
		To::New(folder) => {
			let new = Some(AgentPlacement::NewTab);
			match agents::start(app, folder.clone(), None, said.clone(), new, false) {
				Ok(pane) => {
					app.duo.agent = Some(pane);
					app.duo.scene = Scene::Talk;
					app.duo.cursor = None;
					None
				},
				Err(error) => Some(error),
			}
		},
	};
	if let Some(why) = refused {
		// Nothing said is lost: it waits as a draft.
		app.duo.voice.draft(said);
		app.duo.to = to;
		app.duo.about = about;
		note(app, false, why);
	}
}

/// Sends `prompt` to agents `panes`; why, when none of them takes it.
fn tell(app: &mut Tern, panes: &[u64], prompt: &str) -> Option<String> {
	let (mut told, mut queued) = (0, false);
	let mut refused = None;
	for &pane in panes {
		if let Some(why) = away(app, pane) {
			refused = Some(why);
			continue;
		}
		match agents::try_ask(app, Some(pane), prompt, false) {
			Ok(taken @ ("accepted" | "queued")) => {
				told += 1;
				queued |= taken == "queued";
			},
			Ok("busy") => refused = Some(tr!("duo.note.busy").into_owned()),
			Ok(_) => refused = Some(tr!("duo.note.gone").into_owned()),
			Err(error) => refused = Some(error),
		}
	}
	if told == 0 {
		return refused;
	}
	if let Some(why) = refused {
		note(app, false, why);
	} else if told > 1 {
		note(app, true, tr!("duo.note.told", count = told));
	} else if queued {
		note(app, true, tr!("duo.note.queued"));
	} else {
		touch::haptic(app, Haptic::Success);
	}
	None
}

/// Stops what is on its way to the question of agent `pane`, which was just
/// answered by hand: it must not answer over that. `keeps` it as a draft.
fn withdraw(app: &mut Tern, pane: u64, keeps: bool) {
	let answers = matches!(&app.duo.to, To::Ask(asked) if asked.pane() == pane);
	if answers && !matches!(app.duo.voice.phase(), Phase::Idle | Phase::Draft) {
		let what = if keeps {
			app.duo.voice.hold()
		} else {
			app.duo.voice.discard()
		};
		carry_out(app, what);
	}
}

/// What `said` does to the question it answers, in a few words; empty when
/// it answers none, or the words are the answer.
fn meaning(app: &Tern, said: &str) -> String {
	let To::Ask(asked) = &app.duo.to else {
		return String::new();
	};
	if !asked.stands(app) {
		return String::new();
	}
	match feed::question(app, asked.pane()) {
		Some(Question::Card(item)) => on_card(item, said),
		Some(Question::Sheet(sheet)) => sheet.meaning(said),
		None => String::new(),
	}
}

/// What `said` answers the needs-you card `item`: the button it presses,
/// however it was said.
fn on_card(item: &Item, said: &str) -> String {
	let Some(prompt) = &item.prompt else {
		return String::new();
	};
	let Some(answer) = answer::read(said, prompt) else {
		return tr!("duo.ask.deny_and_say").into_owned();
	};
	let pressed = prompt.events(answer);
	let presses = |answer: Answer| prompt.events(answer) == pressed;
	let row = needs::answers(item)
		.into_iter()
		.find(|row| matches!(row.act, needs::Act::Answer(answer) if presses(answer)));
	if let Some(row) = row {
		return row.label;
	}
	let option = (0..=u8::MAX)
		.zip(&prompt.options)
		.find(|&(at, _)| presses(Answer::Option(at)));
	option.map_or_else(|| tr!("duo.ask.skip").into_owned(), |(_, label)| label.clone())
}

/// Clicks `events` on the sheet agent `pane` asks on.
fn click(app: &mut Tern, pane: u64, events: &[Json]) {
	let Some(term) = app.session.pane_mut(pane).and_then(|p| p.term.as_mut()) else {
		return;
	};
	for event in events {
		term.respond(|screen| screen.surface_event(event));
	}
	app.duo.asked = Some(pane);
}

/// Answers the sheet agent `pane` asks on with `said`, or leaves it and
/// tells the agent. Why, when nobody hears it.
fn fill(app: &mut Tern, pane: u64, said: &str) -> Option<String> {
	let Some(Question::Sheet(sheet)) = feed::question(app, pane) else {
		return Some(tr!("duo.note.question_gone").into_owned());
	};
	let press = |press: Option<sheet::Press>| press.map(|press| press.click).into_iter().collect();
	let events: Vec<Json> = match sheet.hear(said) {
		Heard::Picks(field, picks) => sheet.picks(field, &picks),
		Heard::Goes => press(sheet.go),
		Heard::Skips => press(sheet.skip),
		Heard::Writes(field) => {
			write(app, pane, &sheet, field, said);
			Vec::new()
		},
		Heard::Other(field, other) => {
			app.duo.own = Some(Own {
				pane,
				page: sheet.page(),
				words: said.to_owned(),
				until: app.ui.now + OWN_MS,
			});
			let top = app.duo.top;
			app.ui
				.debounce(top, OWN_MS, |doc| super::defer_tracked(doc, show));
			sheet.pick(field, other)
		},
		Heard::Tells => {
			click(app, pane, &press(sheet.clear()));
			return tell(app, &[pane], said);
		},
	};
	click(app, pane, &events);
	touch::haptic(app, Haptic::Success);
	None
}

/// Puts `words` into field `field` of the sheet agent `pane` asks on, and
/// goes on when it asks nothing else.
fn write(app: &mut Tern, pane: u64, sheet: &Sheet, field: usize, words: &str) {
	let Takes::Words { puts, .. } = &sheet.fields[field].takes else {
		return;
	};
	let mut events = Vec::new();
	match puts {
		Puts::Typed(focus) => {
			click(app, pane, std::slice::from_ref(focus));
			if let Some(term) = app.session.pane_mut(pane).and_then(|p| p.term.as_mut()) {
				term.paste(words, Vec::new());
			}
		},
		Puts::Sent(change) => {
			let mut change = change.clone();
			change["value"] = json!(words);
			events.push(change);
		},
	}
	sheet.go_on(&mut events);
	click(app, pane, &events);
}

/// Keeps up with the sheets answered here: an answer of one's own goes where
/// its sheet made room for it, and a sheet that is gone was answered, unless
/// its computer went.
fn sheets(app: &mut Tern) {
	let sheet = |app: &Tern, pane: u64| match feed::question(app, pane) {
		Some(Question::Sheet(sheet)) => Some(sheet),
		_ => None,
	};
	if let Some(own) = app.duo.own.take() {
		let reached = away(app, own.pane).is_none();
		let room = sheet(app, own.pane)
			.filter(|sheet| reached && sheet.page().asks_as(&own.page))
			.and_then(|sheet| {
				let field = sheet.words()?;
				Some((sheet, field))
			});
		if let Some((sheet, field)) = room {
			write(app, own.pane, &sheet, field, &own.words);
		} else if app.ui.now < own.until || app.duo.voice.phase() != Phase::Idle {
			app.duo.own = Some(own);
		} else {
			// It never did: nothing said is lost.
			app.duo.voice.draft(own.words);
			app.duo.to = hears(app, own.pane);
			note(app, false, tr!("duo.note.answer_above"));
		}
	}
	if let Some(pane) = app.duo.asked
		&& sheet(app, pane).is_none()
	{
		app.duo.asked = None;
		if away(app, pane).is_none() {
			answered(app, Outcome::Answered);
		}
	}
}

/// Answers question `key` with `said`: with the answer it gives, else with
/// a no and the words themselves. Why, when it takes neither.
fn answer(app: &mut Tern, key: Key, said: &str) -> Option<String> {
	let Some(item) = app
		.needs
		.model
		.item(key)
		.filter(|item| item.answered.is_none())
	else {
		return Some(tr!("duo.note.question_gone").into_owned());
	};
	let now = app.ui.now;
	let Some(prompt) = &item.prompt else {
		// It reads what is typed at it.
		return if app.needs.model.reply(&mut app.session, key, said, now) {
			answered(app, Outcome::Answered);
			None
		} else {
			Some(tr!("duo.note.answer_above").into_owned())
		};
	};
	let kind = prompt.kind;
	let answer = answer::read(said, prompt);
	let give = answer.unwrap_or(Answer::Deny);
	if !app.needs.model.answer(&mut app.session, key, give, now) {
		return Some(tr!("duo.note.answer_above").into_owned());
	}
	if answer.is_none() {
		return tell(app, &[key.pane()], said);
	}
	answered(app, Outcome::of(give, kind));
	None
}

/// The answer `act` to question `key` was touched.
fn reply(app: &mut Tern, key: Key, act: needs::Act) {
	let now = app.ui.now;
	let kind = app
		.needs
		.model
		.item(key)
		.and_then(|item| item.prompt.as_ref())
		.map_or(AskKind::Question, |prompt| prompt.kind);
	let outcome = match act {
		needs::Act::Answer(answer) => app
			.needs
			.model
			.answer(&mut app.session, key, answer, now)
			.then_some(Outcome::of(answer, kind)),
		needs::Act::SendReturn => app
			.needs
			.model
			.send_return(&mut app.session, key, now)
			.then_some(Outcome::Answered),
		needs::Act::Copy(code) => {
			app.session.out.copy(code);
			None
		},
		needs::Act::Open(url) => {
			app.system.open_url(url);
			None
		},
		_ => None,
	};
	if let Some(outcome) = outcome {
		answered(app, outcome);
	}
	app.render();
}

/// Says how a question was answered, then goes on to the next agent waiting,
/// unless something else is under way by then.
fn answered(app: &mut Tern, outcome: Outcome) {
	note(app, true, outcome.label());
	let (top, shown) = (app.duo.top, app.duo.agent);
	app.ui.debounce(top, NEXT_MS, move |doc| {
		defer(doc, move |app| {
			let idle = app.duo.voice.phase() == Phase::Idle;
			if idle
				&& app.duo.agent == shown
				&& app.duo.scene == Scene::Talk
				&& let Some(pane) = next(app)
			{
				choose(app, pane);
			}
		});
	});
}

// ------------------------------------------------------------ the controller

/// A controller's button or stick; whether both screens are in use, which
/// take it all: the system would go back or move a focus nobody sees.
pub fn gamepad(app: &mut Tern, event: GamepadEvent) -> bool {
	use GamepadButton as B;
	if !app.duo.on {
		return false;
	}
	let (button, down, repeat) = match event {
		GamepadEvent::Stick { at, .. } => {
			if app.duo.stick == Vec2::ZERO {
				app.duo.scrolled = app.ui.now;
			}
			app.duo.stick = at;
			app.ui.wake_at(app.ui.now);
			return true;
		},
		GamepadEvent::Button { button, down, repeat } => (button, down, repeat),
	};
	if !std::mem::replace(&mut app.duo.letters, true) {
		show(app);
	}
	if above(app) && !matches!(button, B::L2 | B::R2) {
		let key = match button {
			B::Up => stencil_ui::Key::Up,
			B::Down => stencil_ui::Key::Down,
			B::Left => stencil_ui::Key::Left,
			B::Right => stencil_ui::Key::Right,
			B::R1 => stencil_ui::Key::Tab,
			B::A => stencil_ui::Key::Enter,
			B::B => stencil_ui::Key::Escape,
			_ => return true,
		};
		if down {
			extrakeys::press_key(app, key);
			app.drain_deferred();
			show(app);
		}
		return true;
	}
	match button {
		B::L2 | B::R2 => {
			// The flow has the pad, and nobody to talk to.
			if down && !repeat && app.duo.trigger.is_none() && !tailnet::is_open(app) {
				app.duo.trigger = Some(button);
				press(app, Whom::Here);
			} else if !down && app.duo.trigger == Some(button) {
				app.duo.trigger = None;
				act_on(app, Act::Release);
			}
		},
		B::Up | B::Down | B::Left | B::Right if down => {
			let by = match button {
				B::Up => Vec2::new(0.0, -1.0),
				B::Down => Vec2::new(0.0, 1.0),
				B::Left => Vec2::new(-1.0, 0.0),
				_ => Vec2::new(1.0, 0.0),
			};
			steer(app, by);
		},
		_ if !down || repeat => {},
		B::A => letter(app, "A"),
		B::B => letter(app, "B"),
		B::X => letter(app, "X"),
		B::Y => letter(app, "Y"),
		B::L1 | B::R1 => {
			let row = Scene::ROW;
			let at = row.iter().position(|&scene| scene == app.duo.scene);
			let to = match (at, button) {
				(None, _) => Scene::Talk,
				(Some(at), B::L1) => row[at.saturating_sub(1)],
				(Some(at), _) => row[(at + 1).min(row.len() - 1)],
			};
			go(app, to);
		},
		B::Select => {
			let board = app.duo.scene.overall();
			go(app, if board { Scene::Talk } else { Scene::Board });
		},
		B::Start => go(app, Scene::New),
		_ => {},
	}
	true
}

/// Presses the button wearing `letter`, else does what the letter does
/// everywhere.
fn letter(app: &mut Tern, letter: &str) {
	let feed = Rc::clone(&app.duo.link.borrow().feed);
	let ask = match &feed.pad {
		Pad::Ask(ask) if feed.said.stage == feed::Stage::Idle => Some(ask),
		_ => None,
	};
	let rows = ask
		.into_iter()
		.flat_map(feed::Ask::rows)
		.map(|row| &row.button);
	let button = feed
		.foot
		.iter()
		.chain(rows)
		.find(|button| button.letter == letter);
	if let Some(Does::Tap(act)) = button.map(|button| button.does.clone()) {
		return act_on(app, act);
	}
	// The flow's step has the pad: A picks the row the cursor stands on, and
	// no letter does anything else.
	if let Pad::Tailnet(tail) = &feed.pad {
		if letter == "A" && !tail.screen.rows.is_empty() {
			act_on(app, Act::Computer(tail.at, tail.drawn.get(tail.at).cloned()));
		}
		return;
	}
	match letter {
		"A" if matches!(feed.pad, Pad::Setup(_)) => act_on(app, Act::Setup),
		"A" => match app.duo.scene {
			Scene::Board => {
				let at = app.duo.cursor.or(feed.chosen).unwrap_or(0);
				if let Some(pane) = feed.chips.get(at).and_then(|chip| chip.pane) {
					choose(app, pane);
				}
			},
			Scene::New => press(app, Whom::Here),
			_ => {},
		},
		"B" => {
			if app.duo.voice.listens() {
				act_on(app, Act::Cancel);
			} else if let Some(pane) = app
				.duo
				.agent
				.filter(|&pane| app.session.focus_id() != Some(pane))
			{
				// Something opened over the agent, a file it linked.
				choose(app, pane);
			} else {
				go(app, Scene::Talk);
			}
		},
		"Y" => act_on(app, Act::Next),
		_ => {},
	}
}

/// The directional pad: moves among what the pad shows, else to the agent
/// beside this one or by a page.
fn steer(app: &mut Tern, by: Vec2) {
	let feed = Rc::clone(&app.duo.link.borrow().feed);
	let forward = by.x + by.y > 0.0;
	let along = |at: usize, count: usize| {
		if forward {
			(at + 1).min(count.saturating_sub(1))
		} else {
			at.saturating_sub(1)
		}
	};
	touch::haptic(app, Haptic::Selection);
	match &feed.pad {
		Pad::Draft(words, others) if by.y != 0.0 && !others.is_empty() => {
			let _ = words;
			act_on(app, Act::Choose(0));
		},
		Pad::Draft(words, _) => {
			let picked = app.duo.voice.picked();
			let at = if picked.is_empty() {
				words.len().saturating_sub(1)
			} else {
				along(picked.start, words.len())
			};
			if picked != (at..at + 1) {
				act_on(app, Act::Pick(at));
			}
		},
		Pad::Tailnet(tail) => {
			if !tail.screen.rows.is_empty() {
				app.duo.cursor = Some(along(tail.at, tail.screen.rows.len()));
				show(app);
			}
		},
		Pad::Ask(ask) if by.y != 0.0 => {
			app.duo.cursor = Some(along(ask.at, ask.stops()));
			show(app);
		},
		Pad::Ask(feed::Ask { back: Some(back), .. }) if !forward => act_on(app, back.clone()),
		Pad::Board => {
			let count = feed.chips.iter().filter(|chip| chip.pane.is_some()).count();
			let at = app.duo.cursor.or(feed.chosen).unwrap_or(0);
			let columns = upper::columns(count);
			let to = if by.x != 0.0 {
				along(at, count)
			} else if forward {
				at + columns
			} else {
				at.wrapping_sub(columns)
			};
			app.duo.cursor = Some(if to < count { to } else { at });
			show(app);
		},
		Pad::New(folders) => {
			app.duo.folder = along(app.duo.folder, folders.len());
			show(app);
		},
		Pad::Changes(_) => step(app, forward),
		_ if by.y != 0.0 => page(app, forward),
		_ => {
			let panes: Vec<u64> = feed.chips.iter().filter_map(|chip| chip.pane).collect();
			if let Some(&pane) = panes.get(along(feed.chosen.unwrap_or(0), panes.len())) {
				choose(app, pane);
			}
		},
	}
}

// ------------------------------------------------------------ scenarios

/// The two screens' world command (see `world`).
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Goes to a scene: the board, an agent's chat, its changes, a new
	/// agent.
	#[op("duo scene {scene}")]
	Scene(Scene),
	/// Uses two screens, as on a handheld that has them (bare: on), or one:
	/// the lower one is the document `target lower` names. `gamepad` and
	/// `speech` play its controller and recognizer.
	#[op("duo [{on}]")]
	On(Option<OnOff>),
}

impl Script {
	/// Runs it.
	pub fn run(&self, app: &mut Tern) {
		match self {
			Self::Scene(scene) => go(app, *scene),
			Self::On(on) => {
				let on = on.is_none_or(OnOff::on);
				app.duo.forced = on;
				// The handheld is a touch client of another machine's agents.
				super::phone::touch_first(app, on);
				app.render();
			},
		}
	}
}

/// The two screens in the app's state (`duo`).
pub fn state(app: &Tern) -> Json {
	let duo = &app.duo;
	if !duo.on {
		return json!({ "on": false });
	}
	let feed = Rc::clone(&duo.link.borrow().feed);
	let labels = |buttons: &[feed::Button]| -> Vec<String> {
		buttons.iter().map(|button| button.label.clone()).collect()
	};
	json!({
		"on": true,
		"scene": duo.scene.key(),
		"agents": feed.chips.iter().map(|chip| &chip.name).collect::<Vec<_>>(),
		"shown": feed.chosen.map(|at| &feed.chips[at].name),
		"said": {
			"stage": feed.said.stage.key(),
			"text": feed.said.reads.iter().filter(|part| !part.is_empty()).cloned().collect::<Vec<_>>().join(" "),
			"to": feed.said.to,
			"means": feed.said.means,
			"about": feed.said.about,
		},
		"asks": match &feed.pad {
			Pad::Ask(ask) => Some(json!({
				"title": ask.title,
				"code": ask.code,
				"step": ask.step,
				"answers": ask.rows().map(|row| &row.button.label).collect::<Vec<_>>(),
				"words": ask.parts.iter().any(|part| matches!(part, feed::Part::Words(_))),
			})),
			_ => None,
		},
		"tailnet": match &feed.pad {
			Pad::Tailnet(tail) => Some(json!({
				"kind": tail.screen.kind.key(),
				"title": tail.screen.title,
				"rows": tail.screen.rows.iter().map(|row| &row.label).collect::<Vec<_>>(),
				"at": tail.at,
				"machine": tail.machine.as_ref().map(|machine| &machine.node.name),
				"field": tail.screen.field.as_ref().map(|field| &field.label),
				"busy": tail.screen.busy,
			})),
			_ => None,
		},
		"foot": labels(&feed.foot),
		"cursor": feed.cursor,
		"note": feed.note.as_ref().map(|(_, text)| text),
	})
}

#[cfg(test)]
mod tests;
