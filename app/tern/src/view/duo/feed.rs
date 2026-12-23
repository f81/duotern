//! What the lower screen shows ([`Feed`]), read from the window's state.
//!
//! The lower screen decides nothing. Every chip, row and button here says
//! what it does ([`Act`]); touched, it comes back to the window, which
//! carries it out ([`super::carry`]).

use std::{path::PathBuf, sync::Arc};

use serde_json::Value;
use stencil_i18n::tr;
use stencil_window::system::SpeechAccess;
use tern_icons::Icon;
use tern_surface::{props::Props, review::FileMap};

use super::{
	super::{
		commands::Command, deck, link, needs, phone, standing::Group, tailnet, theme_picker, zoom,
	},
	About, Asked, BLIP_MS, Scene, Setting, Tern, To,
	sheet::{self, Sheet, Takes},
	voice::{self, Phase},
};
use crate::{
	attention::{Answer, PromptAction},
	daemon::remote::pair::Link,
	needs::{Item, Key},
	plugins::ops::agents,
	program::Program,
	session::{Pane, Session, dir_name, hosts::HostState},
	themes::Variant,
};

/// Who hears what is said, from where talk was pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Whom {
	/// Whoever the scene shows.
	Here,
	/// This agent.
	Agent(u64),
	/// Every agent.
	Everyone,
}

/// Something touched on the lower screen.
#[derive(Clone, Debug, PartialEq)]
pub enum Act {
	/// Talk is pressed.
	Press(Whom),
	/// Talk is let go.
	Release,
	/// Talk is let go, listening on.
	Lock,
	/// What is being said is dropped.
	Cancel,
	/// This agent hears it too.
	Also(u64),
	/// The message on its way out is kept as a draft.
	TakeBack,
	/// The draft goes out.
	Send,
	/// The draft is dropped.
	Discard,
	/// A word of the draft is picked, or let go.
	Pick(usize),
	/// Talk is pressed on a word of the draft, to say it again.
	Again(usize),
	/// The picked words go.
	Cut,
	/// The draft is what it may have been meant as instead.
	Choose(usize),
	/// This message goes out, as if said.
	Say(String),
	/// This answer goes to what is asked.
	Reply(Key, needs::Act),
	/// These clicks go to the sheet the agent asks on.
	Click(Vec<Value>),
	/// The agent stops what it does.
	Stop,
	/// The agent waiting longest after this one shows.
	Next,
	/// An agent's chat shows.
	Show(u64),
	/// Carly's conversation shows.
	Carly,
	/// A scene shows.
	Go(Scene),
	/// The new agent works in this folder.
	Folder(usize),
	/// The diff scrolls to this share of a file.
	Seek(usize, f32),
	/// The user is asked for what listening lacks.
	Setup,
	/// This is turned on, or off.
	Set(Setting),
	/// This opens on the upper screen.
	Open(Command),
	/// What is open there closes.
	Close,
	/// The clipboard holds a computer's pairing link.
	Paste,
	/// The Tailscale flow opens: signing in, or the computers on the tailnet.
	Tailnet,
	/// The computer that did not answer is connected to again.
	Reconnect,
	/// This button of the flow's step is pressed.
	Step(tailnet::Does),
	/// This row of the flow's step is picked, drawn as this computer when it
	/// lists them.
	Computer(usize, Option<tailnet::Drawn>),
	/// The computer asked about is paired with, or not.
	Pair(bool),
}

/// What a button does.
#[derive(Clone, Debug, PartialEq)]
pub enum Does {
	/// Touched, this.
	Tap(Act),
	/// Held, talks to them.
	Talk(Whom),
}

/// How a button stands out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Weight {
	/// Among the others.
	#[default]
	Plain,
	/// The likely one.
	Lead,
	/// It drains until the message is out.
	Drains,
}

/// A button along the foot, or a row answering a question.
#[derive(Clone, Debug, PartialEq)]
pub struct Button {
	/// What it says.
	pub label:  String,
	/// Its icon.
	pub icon:   Option<Icon>,
	/// What it does.
	pub does:   Does,
	/// How it stands out.
	pub weight: Weight,
	/// The controller button that does it too, or none.
	pub letter: &'static str,
}

impl Button {
	fn tap(label: impl Into<String>, act: Act) -> Self {
		Self {
			label:  label.into(),
			icon:   None,
			does:   Does::Tap(act),
			weight: Weight::Plain,
			letter: "",
		}
	}

	/// Sends `said` as if it had been said.
	fn say(label: impl Into<String>, said: impl Into<String>) -> Self {
		Self::tap(label, Act::Say(said.into()))
	}

	fn talk(label: impl Into<String>, whom: Whom) -> Self {
		Self { does: Does::Talk(whom), ..Self::tap(label, Act::Release) }.icon(Icon::Mic)
	}

	const fn icon(mut self, icon: Icon) -> Self {
		self.icon = Some(icon);
		self
	}

	const fn letter(mut self, letter: &'static str) -> Self {
		self.letter = letter;
		self
	}

	const fn weight(mut self, weight: Weight) -> Self {
		self.weight = weight;
		self
	}
}

/// Someone to talk to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chip {
	/// Its pane; `None` for Carly while she has none.
	pub pane:  Option<u64>,
	/// Its icon.
	pub card:  deck::Card,
	/// A short name: a titled session's code, else its title.
	pub name:  String,
	/// What the work is called, when the name is a code.
	pub title: String,
	/// What it asks of the user.
	pub group: Group,
	/// What it does, waits on or ended with, in a few words.
	pub head:  String,
	/// What that is about.
	pub line:  String,
	/// How long it has been at it, or how long ago it stopped.
	pub at:    String,
	/// Its computer does not answer.
	pub gone:  bool,
	/// It hears what is being said.
	pub hears: bool,
}

impl Chip {
	/// How it stands, in a word.
	pub fn standing(&self) -> std::borrow::Cow<'_, str> {
		if self.gone {
			self.head.as_str().into()
		} else {
			self.group.heading()
		}
	}
}

/// A question an agent waits on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ask {
	/// What it asks.
	pub title:  String,
	/// The command or file it asks about, as code.
	pub code:   String,
	/// More of it.
	pub detail: String,
	/// Which of its questions this is (from 1), and of how many.
	pub step:   Option<(usize, usize)>,
	/// How long is left to answer.
	pub left:   String,
	/// To the question before.
	pub back:   Option<Act>,
	/// What it takes, top to bottom.
	pub parts:  Vec<Part>,
	/// The row A presses.
	pub at:     usize,
	/// The buttons that leave it or go on.
	pub foot:   Vec<Button>,
	/// The last of them sends what the rows hold: the cursor goes on to it
	/// past them.
	pub goes:   bool,
	/// It is a sheet, which the upper screen shows in full.
	pub sheet:  bool,
	/// An agent asks it, so it can be answered aloud.
	pub agent:  bool,
}

impl Ask {
	/// Whether it can be answered with a touch here.
	pub fn answerable(&self) -> bool {
		self.rows().next().is_some() || !self.foot.is_empty()
	}

	/// How many places the cursor stands at: the rows, and what sends them.
	pub fn stops(&self) -> usize {
		self.rows().count() + usize::from(self.goes)
	}

	/// The answers it takes.
	pub fn rows(&self) -> impl Iterator<Item = &Row> {
		self.parts.iter().filter_map(|part| match part {
			Part::Row(row) => Some(row),
			_ => None,
		})
	}
}

/// Something a question takes.
#[derive(Clone, Debug, PartialEq)]
pub enum Part {
	/// What the parts after it are about, where there are several.
	Caption(String),
	/// An answer.
	Row(Row),
	/// Words, as far as they were said.
	Words(String),
}

/// An answer to a question.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
	/// The answer.
	pub button: Button,
	/// What it comes to.
	pub detail: String,
	/// Whether it is picked, where it stays to be seen.
	pub mark:   Option<Mark>,
}

/// How an answer shows it is picked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
	/// It alone can be.
	One(bool),
	/// So can the others.
	Many(bool),
}

/// What an agent changed, and what of it the upper screen shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Map {
	/// The changed files.
	pub files: Arc<[FileMap]>,
	/// The file in view and the share of its lines above the view's top and
	/// bottom edges.
	pub view:  Option<(usize, f32, f32)>,
}

/// A folder a new agent can work in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
	/// The folder.
	pub path:   PathBuf,
	/// Its name.
	pub name:   String,
	/// Where it is.
	pub place:  String,
	/// The new agent works in it.
	pub picked: bool,
}

/// A word of a draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Word {
	/// The word.
	pub text:   String,
	/// It is picked, for what is said next to replace.
	pub picked: bool,
	/// It is being said.
	pub live:   bool,
}

/// A step of the Tailscale flow, as both screens show it.
#[derive(Clone, Debug, PartialEq)]
pub struct Tail {
	/// The step.
	pub screen:  tailnet::Screen,
	/// The row A picks.
	pub at:      usize,
	/// The directional pad has moved to a row: without it (a touch only) no
	/// computer is singled out.
	pub pointed: bool,
	/// The computer under the cursor, when the step lists them.
	pub machine: Option<crate::tailnet::Machine>,
	/// The computers of its rows, which a touch is meant for.
	pub drawn:   Vec<tailnet::Drawn>,
	/// What the tailnet is called, when the step lists its computers.
	pub tailnet: String,
	/// The computer being joined, while one is.
	pub joining: Option<stencil_net::tailscale::Node>,
	/// What tells the computer under the cursor from another
	/// ([`tailnet::whose_machine`]).
	pub who:     Option<String>,
	/// The same for the computer being joined.
	pub joined:  Option<String>,
}

impl Tail {
	/// The icon the step wears: the one of the computer it is about, which
	/// keeps it from its row on, else the step's own.
	pub fn mark(&self) -> Icon {
		use tailnet::Kind;
		let computer = match self.screen.kind {
			Kind::Machines if self.pointed => self.machine.as_ref().map(|machine| &machine.node),
			Kind::Account | Kind::Joining => self.joining.as_ref(),
			_ => None,
		};
		if let Some(node) = computer {
			return tailnet::os_icon(&node.os);
		}
		match self.screen.kind {
			Kind::SignIn => Icon::Globe,
			Kind::Approval | Kind::Confirm => Icon::Shield,
			Kind::Machines | Kind::Joining => Icon::Laptop,
			Kind::Account => Icon::User,
			Kind::Password => Icon::Lock,
			Kind::Failed => Icon::X,
		}
	}
}

/// What the lower screen's pad shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Pad {
	/// No computer is connected, so nothing runs; how Tailscale helps to
	/// find one.
	Connect(tailnet::Finds),
	/// The computer shown last is on its way back, or (`true`) did not
	/// answer; the upper screen names it.
	Returns(bool),
	/// A step of the Tailscale flow: signing in and picking a computer.
	Tailnet(Tail),
	/// Something else is open on the upper screen, and used there.
	Above,
	/// What the device lacks to listen.
	Setup(SpeechAccess),
	/// The agent talked to; the whole pad is talk.
	#[default]
	Talk,
	/// Its question.
	Ask(Ask),
	/// Every agent, each a key to talk to it.
	Board,
	/// What it changed.
	Changes(Map),
	/// Where a new agent works.
	New(Vec<Folder>),
	/// A message taken back, word by word, and what else it may have been.
	Draft(Vec<Word>, Vec<String>),
}

/// How far the message being said is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage {
	/// Nothing is said.
	#[default]
	Idle,
	/// The microphone opens.
	Opening,
	/// It listens while talk is held.
	Held,
	/// It listens with nothing held.
	Locked,
	/// The last words settle.
	Settling,
	/// It is on its way out.
	Leaving,
	/// It waits.
	Draft,
}

impl Stage {
	/// Its `data-stage` value (`duo.css`, `duo-lower.css`).
	pub const fn key(self) -> &'static str {
		match self {
			Self::Idle => "idle",
			Self::Opening => "opening",
			Self::Held => "held",
			Self::Locked => "locked",
			Self::Settling => "settling",
			Self::Leaving => "leaving",
			Self::Draft => "draft",
		}
	}

	/// Whether the microphone is, or is about to be, open.
	pub const fn listens(self) -> bool {
		matches!(self, Self::Opening | Self::Held | Self::Locked)
	}
}

/// The message being said.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Said {
	/// How far it is.
	pub stage: Stage,
	/// The words before what is being heard, that, and the words after it.
	pub reads: [String; 3],
	/// Who hears it.
	pub to:    String,
	/// What it does, when it answers a question.
	pub means: String,
	/// What it is about, when the diff is up: a file and its lines.
	pub about: String,
}

/// The window's look, for the lower screen to wear too.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Look {
	/// Its colors.
	pub variant: Option<Variant>,
	/// The CSS theme over them.
	pub sheet:   Option<Arc<str>>,
	/// Dark rather than light.
	pub dark:    bool,
	/// The interface's size.
	pub zoom:    f32,
	/// Motion is reduced.
	pub still:   bool,
}

/// Everything the lower screen shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Feed {
	/// The window's look.
	pub look:     Look,
	/// The scene.
	pub scene:    Scene,
	/// The agents and Carly.
	pub chips:    Vec<Chip>,
	/// The one the upper screen shows.
	pub chosen:   Option<usize>,
	/// What the pad shows.
	pub pad:      Pad,
	/// The buttons under it.
	pub foot:     Vec<Button>,
	/// The folder a new agent will work in, while one is to start.
	pub folder:   String,
	/// No computer is connected yet: the upper screen says how to.
	pub connects: bool,
	/// The button A presses, once the directional pad moved to one.
	pub cursor:   Option<usize>,
	/// The message being said.
	pub said:     Said,
	/// What just happened, and whether it went well.
	pub note:     Option<(bool, String)>,
	/// The computer in use, while it does not answer.
	pub away:     Option<Away>,
	/// A controller is in use, so buttons name its own.
	pub letters:  bool,
}

/// The computer the scene is about, while it does not answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Away {
	/// What it is called.
	pub name: String,
	/// How far gone it is.
	pub gone: Gone,
}

/// How far gone a computer that does not answer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gone {
	/// What it showed stays, and it may be back any moment.
	Lost,
	/// It is connected to anew, and shows nothing until it is.
	Returning,
	/// It was given up on: only trying again helps.
	Failed,
}

/// The computer the scene is about while it does not answer, once that is
/// worth a word. The board says it of each agent.
fn away(app: &Tern) -> Option<Away> {
	let lost = app.duo.lost.filter(|_| !app.duo.scene.overall())?;
	let host = app.session.host(lost.host)?;
	let gone = match host.link.state {
		_ if lost.failed => Gone::Failed,
		HostState::Stalled | HostState::Reconnecting { .. } => Gone::Lost,
		_ => Gone::Returning,
	};
	(lost.failed || app.ui.now - lost.since >= BLIP_MS)
		.then(|| Away { name: host.name.clone(), gone })
}

/// What to call the agent of pane `p`, beside its `card`: a titled session's
/// code, else its title. One that has not said what it works on is called by
/// its folder, but for home and the root: its program's name tells nobody
/// apart.
fn called(p: &Pane, card: &deck::Card) -> String {
	if let Some(mark) = p.mark() {
		return mark.code.to_owned();
	}
	let title = card.beside(p.label());
	let command = p.agent.command.as_deref();
	let word = command.and_then(|command| command.split_whitespace().next());
	let unnamed = !p.is_carly()
		&& [Some(card.program.label()), word]
			.into_iter()
			.flatten()
			.any(|own| title.eq_ignore_ascii_case(own));
	match dir_name(&p.dir.path) {
		folder if unnamed && !matches!(&*folder, "" | "~" | "/") => folder,
		_ => title,
	}
}

/// The panes to talk to in session `s`: its agents and Carly's.
pub fn roster(s: &Session) -> impl Iterator<Item = &Pane> + Clone {
	s.panes.iter().filter(|p| p.is_agent() || p.is_carly())
}

/// Reads what the lower screen shows now.
pub fn read(app: &mut Tern) -> Feed {
	let chips = chips(app);
	let chosen = chips
		.iter()
		.position(|chip| chip.pane.is_some() && chip.pane == app.duo.agent);
	let tail = tail(app);
	let away = away(app);
	let cover = cover(app, tail, away.as_ref());
	land(app, cover.is_some());
	let pad = cover.unwrap_or_else(|| pad(app, chosen.map(|at| &chips[at])));
	let foot = foot(app, chosen.map(|at| &chips[at]), &pad);
	let picked = folders(app).into_iter().find(|folder| folder.picked);
	Feed {
		look: look(app),
		scene: app.duo.scene,
		foot,
		folder: picked
			.filter(|_| app.duo.scene == Scene::New)
			.map_or_default(|folder| folder.name),
		connects: phone::greets(app),
		cursor: app.duo.cursor,
		said: said(app, &chips),
		note: app.duo.note.clone(),
		away,
		letters: app.duo.letters,
		chips,
		chosen,
		pad,
	}
}

fn look(app: &Tern) -> Look {
	let shown = app.session.themes.get(theme_picker::shown(app));
	Look {
		variant: shown.map(|theme| theme.variant),
		sheet:   shown.and_then(|theme| theme.sheet.clone()),
		dark:    app.ui.preferences().dark,
		zoom:    zoom::factor(app),
		still:   app.ui.reduced_motion,
	}
}

fn chips(app: &mut Tern) -> Vec<Chip> {
	let now = stencil_time::clock::now();
	let asking: Vec<(u64, String)> = roster(&app.session)
		.filter_map(|p| Some((p.id, asks(app, p.id)?)))
		.collect();
	let Tern { session: s, duo, .. } = app;
	duo.tiles.clear();
	duo.reads.retain(|pane| s.pane(pane).is_some());
	let hears = |pane: u64| match &duo.to {
		To::Agents(panes) => panes.contains(&pane),
		To::Ask(asked) => asked.pane() == pane,
		To::Carly | To::New(_) => false,
	};
	let said = duo.voice.phase() != Phase::Idle;
	let mut chips = Vec::new();
	let mut names: Vec<String> = Vec::new();
	for p in roster(s) {
		let mut digest = duo.reads.digest(s, p, now);
		// What it was at last is no word on what it is at now.
		let gone = s
			.remote_host_of(p.id)
			.filter(|host| host.link.state != HostState::Connected);
		if let Some(host) = gone {
			digest.group = Group::Idle;
			digest.head = if host.link.failed() {
				tr!("duo.board.away").into_owned()
			} else {
				tr!("phone.shell.reconnecting").into_owned()
			};
			digest.line.clone_from(&host.name);
			digest.at.clear();
		}
		let card = deck::Card::of(s, p);
		let name = called(p, &card);
		// Namesakes are told apart by their order.
		let namesakes = names.iter().filter(|known| **known == name).count();
		names.push(name.clone());
		let mut chip = Chip {
			pane: Some(p.id),
			card,
			name: if namesakes > 0 {
				format!("{name} {}", namesakes + 1)
			} else {
				name
			},
			title: p.mark().map_or_default(|mark| mark.title.to_owned()),
			group: digest.group,
			head: digest.head.clone(),
			line: digest.line.clone(),
			at: digest.at.clone(),
			gone: gone.is_some(),
			hears: said && hears(p.id),
		};
		// Its question is up whether or not its program says it waits.
		if digest.group != Group::Waiting
			&& gone.is_none()
			&& let Some((_, asks)) = asking.iter().find(|(pane, _)| *pane == p.id)
		{
			chip.group = Group::Waiting;
			chip.head = Group::Waiting.heading().into_owned();
			chip.line.clone_from(asks);
		}
		chips.push(chip);
		duo.tiles.push(digest);
	}
	if !s.panes.iter().any(Pane::is_carly) {
		chips.push(Chip {
			pane:  None,
			card:  deck::Card {
				pane:    0,
				program: Program::Carly,
				icon:    None,
				glyph:   None,
				mark:    None,
				still:   false,
			},
			name:  Program::Carly.label().to_owned(),
			title: String::new(),
			group: Group::Idle,
			head:  String::new(),
			line:  String::new(),
			at:    String::new(),
			gone:  false,
			hears: said && duo.to == To::Carly,
		});
	}
	chips
}

/// What an agent waits on.
#[expect(clippy::large_enum_variant, reason = "read and matched at once, never kept")]
pub enum Question<'a> {
	/// A sheet of its own.
	Sheet(Sheet),
	/// What a needs-you card asks: an approval, a sign-in, a notification.
	Card(&'a Item),
}

/// What pane `pane` waits on, while it still does.
pub fn question(app: &Tern, pane: u64) -> Option<Question<'_>> {
	let card = app
		.needs
		.model
		.item(Key::Waits(pane))
		.filter(|item| item.answered.is_none());
	let term = app.session.pane(pane)?.term.as_ref();
	term
		.and_then(|term| sheet::read(term.screen(), card.is_some()))
		.map(Question::Sheet)
		.or_else(|| card.map(Question::Card))
}

/// What pane `pane`'s agent asks now, but for a question put off.
pub fn asks(app: &Tern, pane: u64) -> Option<String> {
	match question(app, pane)? {
		Question::Sheet(sheet) => (!sheet.parked).then_some(sheet.title),
		Question::Card(item) => Some(item.title.clone()),
	}
}

/// Notes the question the pad asks for the agent shown, none while something
/// else has the pad (`covered`). One that just landed there has the cursor on
/// its first row, and takes no answer for a moment ([`needs::ARM_MS`]): what
/// is pressed just then was meant for what stood there before.
fn land(app: &mut Tern, covered: bool) {
	let asked = app
		.duo
		.agent
		.filter(|_| app.duo.scene == Scene::Talk && !covered)
		.and_then(|pane| Asked::now(app, pane));
	if asked != app.duo.asking {
		app.duo.armed = app.ui.now + needs::ARM_MS;
		app.duo.cursor = None;
		app.duo.asking = asked;
	}
}

/// The Tailscale flow's step while it is open. A new step puts the cursor
/// back on its first row.
fn tail(app: &mut Tern) -> Option<Tail> {
	let screen = tailnet::screen(app);
	let step = screen
		.as_ref()
		.map(|screen| (screen.kind, screen.rows.is_empty()));
	if std::mem::replace(&mut app.duo.step, step) != step {
		app.duo.cursor = None;
	}
	let screen = screen?;
	let at = app
		.duo
		.cursor
		.unwrap_or(0)
		.min(screen.rows.len().saturating_sub(1));
	let listing = screen.kind == tailnet::Kind::Machines;
	let accounts = if listing {
		crate::tailnet::accounts()
	} else {
		Vec::new()
	};
	let drawn = if listing {
		tailnet::drawn(app)
	} else {
		Vec::new()
	};
	// The computer drawn at that row, by its identity: names are not unique.
	let machine = drawn.get(at).and_then(tailnet::computer);
	let who = machine.as_ref().and_then(tailnet::whose_machine);
	// Its account's tailnet, else the first there is.
	let account = machine
		.as_ref()
		.and_then(|machine| {
			accounts
				.iter()
				.find(|account| account.id == machine.account)
		})
		.or_else(|| accounts.first());
	let named = account.map_or_default(|account| account.status.tailnet.clone());
	Some(Tail {
		screen,
		at,
		pointed: app.duo.cursor.is_some(),
		machine,
		drawn,
		tailnet: named,
		joining: tailnet::joining(app),
		who,
		joined: tailnet::joining_whose(app),
	})
}

/// What has the pad whatever the scene: `tail` is the Tailscale flow's step,
/// `away` the computer in use that does not answer.
fn cover(app: &Tern, tail: Option<Tail>, away: Option<&Away>) -> Option<Pad> {
	let duo = &app.duo;
	if let Some(link) = &duo.pairs {
		return Some(Pad::Ask(pairing(link, duo.cursor)));
	}
	if super::above(app) {
		return Some(Pad::Above);
	}
	if let Some(tail) = tail {
		return Some(Pad::Tailnet(tail));
	}
	if phone::greets(app) {
		return Some(match link::cold_host(&app.session) {
			Some(host) => Pad::Returns(matches!(host.link.state, HostState::Failed(_))),
			None => Pad::Connect(tailnet::finds(app)),
		});
	}
	match away.map(|away| away.gone) {
		Some(Gone::Failed) => Some(Pad::Returns(true)),
		Some(Gone::Returning) => Some(Pad::Returns(false)),
		Some(Gone::Lost) | None => duo.voice.drafts().then(|| draft(app)),
	}
}

/// What the pad shows for the scene.
fn pad(app: &Tern, chosen: Option<&Chip>) -> Pad {
	let duo = &app.duo;
	let lacks = duo.access.filter(|&access| access != SpeechAccess::Ready);
	match duo.scene {
		Scene::Board => Pad::Board,
		Scene::Changes => Pad::Changes(Map {
			files: duo.files.clone(),
			view:  duo
				.view
				.as_ref()
				.map(|view| (view.file, view.from, view.to)),
		}),
		Scene::Settings => Pad::Ask(settings(app)),
		Scene::New => lacks.map_or_else(|| Pad::New(folders(app)), Pad::Setup),
		Scene::Talk => match chosen.and_then(|chip| question(app, chip.pane?)) {
			Some(Question::Sheet(sheet)) if !sheet.parked => Pad::Ask(on_sheet(&sheet, duo.cursor)),
			Some(Question::Card(item)) => Pad::Ask(on_card(app, item, duo.cursor)),
			_ => lacks.map_or(Pad::Talk, Pad::Setup),
		},
	}
}

fn draft(app: &Tern) -> Pad {
	let voice = &app.duo.voice;
	let [before, live, after] = voice.reads();
	let picked = voice.picked();
	let mut words = Vec::new();
	for (text, live) in [(before, false), (live, true), (after, false)] {
		for word in voice::words(&text) {
			words.push(Word {
				text: text[word].to_owned(),
				picked: picked.contains(&words.len()),
				live,
			});
		}
	}
	let others = if voice.listens() {
		Vec::new()
	} else {
		voice.others().iter().take(3).cloned().collect()
	};
	Pad::Draft(words, others)
}

/// Whether to pair with the computer `link` names, by what tells it from
/// another.
fn pairing(link: &Link, cursor: Option<usize>) -> Ask {
	let at = cursor.unwrap_or(0);
	let answers = [
		(tr!("stage.ask.pair"), Act::Pair(true), "A"),
		(tr!("duo.foot.cancel"), Act::Pair(false), "B"),
	];
	let parts = answers
		.into_iter()
		.enumerate()
		.map(|(i, (label, act, letter))| {
			let button = Button::tap(label, act).letter(letter);
			let button = if i == at {
				button.weight(Weight::Lead)
			} else {
				button
			};
			Part::Row(Row { button, detail: String::new(), mark: None })
		});
	let facts = [
		tr!("stage.ask.address", link_spec = stencil_i18n::Arg::display(&link.spec())),
		tr!("stage.ask.host_key", link_fingerprint = stencil_i18n::Arg::display(&link.fingerprint)),
	];
	let name = crate::paste::replace_controls(&link.name);
	Ask {
		title: tr!("stage.ask.pair_with", name = AsRef::<str>::as_ref(&name)),
		detail: facts.join("\n"),
		parts: parts.collect(),
		at,
		..Ask::default()
	}
}

/// Adds a computer: from the tailnet where Tern can join one, else by a link.
fn add() -> Button {
	if crate::tailnet::available() {
		Button::tap(tr!("duo.prefs.add"), Act::Tailnet).icon(Icon::Plus)
	} else {
		Button::tap(tr!("duo.prefs.add"), Act::Paste).icon(Icon::Link)
	}
}

/// How the two screens work, and the way to every other setting.
fn settings(app: &Tern) -> Ask {
	let settings = &app.session.settings;
	let switches = [
		(
			Setting::TalkSends,
			settings.talk_sends,
			tr!("duo.prefs.talk_sends"),
			tr!("duo.prefs.talk_sends_detail"),
		),
		(
			Setting::BothScreens,
			settings.both_screens,
			tr!("duo.prefs.both_screens"),
			tr!("duo.prefs.both_screens_detail"),
		),
	];
	let mut rows: Vec<Row> = switches
		.into_iter()
		.map(|(setting, on, label, detail)| Row {
			button: Button::tap(label, Act::Set(setting)),
			detail: detail.into_owned(),
			mark:   Some(Mark::Many(on)),
		})
		.collect();
	let opens = [
		(Command::SwitchHost, tr!("duo.prefs.computers"), tr!("duo.prefs.computers_detail")),
		(Command::Preferences, tr!("duo.prefs.all"), tr!("duo.prefs.all_detail")),
	];
	rows.extend(opens.into_iter().map(|(command, label, detail)| Row {
		button: Button::tap(label, Act::Open(command)).icon(Icon::ArrowUp),
		detail: detail.into_owned(),
		mark:   None,
	}));
	let at = app.duo.cursor.unwrap_or(0);
	if let Some(row) = rows.get_mut(at) {
		row.button.letter = "A";
	}
	Ask {
		title: tr!("duo.prefs.title").into_owned(),
		parts: rows.into_iter().map(Part::Row).collect(),
		at,
		foot: vec![
			add().letter("X"),
			Button::tap(tr!("duo.foot.done"), Act::Go(Scene::Board)).letter("B"),
		],
		..Ask::default()
	}
}

/// The tool an approval is for, and what it would work on.
fn tool(app: &Tern, item: &Item) -> Option<(String, String)> {
	let PromptAction::ToolApproval { node, .. } = &item.prompt.as_ref()?.action else {
		return None;
	};
	let term = app.session.pane(item.key.pane())?.term.as_ref()?;
	let p = Props(term.screen().surfaces().live()?.doc().get(node)?.props());
	let named = |key| {
		p.str(key)
			.filter(|name| !name.is_empty())
			.map(str::to_owned)
	};
	Some((named("title")?, named("target")?))
}

/// What a needs-you card asks, row `cursor` the one A presses.
fn on_card(app: &Tern, item: &Item, cursor: Option<usize>) -> Ask {
	let at = cursor.unwrap_or(0);
	let rows = needs::answers(item)
		.into_iter()
		.enumerate()
		.map(|(i, choice)| {
			// A letter that does more than allow this once would be pressed for
			// what it does elsewhere.
			let denies = choice.act == needs::Act::Answer(Answer::Deny);
			let button = Button::tap(choice.label, Act::Reply(item.key, choice.act));
			let button = if i == at {
				button.letter("A").weight(Weight::Lead)
			} else {
				button.letter(if denies { "X" } else { "" })
			};
			Part::Row(Row { button, detail: String::new(), mark: None })
		});
	let mut parts: Vec<Part> = rows.collect();
	if item.reply {
		parts.push(Part::Words(String::new()));
	}
	let detail = item
		.prompt
		.as_ref()
		.and_then(|prompt| prompt.detail.clone());
	let (title, code) = tool(app, item).map_or_else(
		|| (item.title.clone(), String::new()),
		|(tool, target)| (tr!("duo.ask.allow", tool = tool.as_str()), target),
	);
	Ask { title, code, detail: detail.unwrap_or_default(), parts, at, agent: true, ..Ask::default() }
}

/// What a sheet asks, row `cursor` the one A presses, else the one the sheet
/// stands on.
fn on_sheet(sheet: &Sheet, cursor: Option<usize>) -> Ask {
	let alone = sheet.fields.len() == 1;
	let stands = sheet.fields.iter().find_map(|field| match field.takes {
		Takes::Choices { at, .. } => Some(at),
		Takes::Words { .. } => None,
	});
	let at = cursor.or(stands).unwrap_or(0);
	let mut parts = Vec::new();
	let (mut count, mut settled) = (0, false);
	for (f, field) in sheet.fields.iter().enumerate() {
		if !field.label.is_empty() {
			parts.push(Part::Caption(field.label.clone()));
		}
		let (many, choices) = match &field.takes {
			Takes::Choices { many, choices, .. } => (*many, choices),
			Takes::Words { text, .. } => {
				settled = true;
				parts.push(Part::Words(text.clone()));
				continue;
			},
		};
		// A touch answers the one question of a page at once: nothing stays
		// to be seen unless it was answered before.
		let shows = many || !alone || choices.iter().any(|choice| choice.on);
		settled |= shows;
		for (i, choice) in choices.iter().enumerate() {
			let mut button = Button::tap(&choice.label, Act::Click(sheet.pick(f, i)));
			if count == at {
				button = button.letter("A");
				if !many {
					button = button.weight(Weight::Lead);
				}
			}
			let mark = shows.then_some(if many {
				Mark::Many(choice.on)
			} else {
				Mark::One(choice.on)
			});
			// The sheet says to type it, which nobody can here.
			let detail = if choice.other {
				tr!("duo.pad.say_answer").into_owned()
			} else {
				choice.detail.clone()
			};
			parts.push(Part::Row(Row { button, detail, mark }));
			count += 1;
		}
	}
	let press =
		|press: &sheet::Press| Button::tap(&press.label, Act::Click(vec![press.click.clone()]));
	let mut foot: Vec<Button> = sheet
		.skip
		.iter()
		.map(|skip| press(skip).letter("X"))
		.collect();
	let go = sheet.go.as_ref().filter(|_| settled || parts.is_empty());
	let goes = go.is_some();
	if let Some(go) = go {
		// The letter that goes to the next agent everywhere else must not send
		// what nobody read: A does, once the cursor went past the last row.
		let letter = if at >= count { "A" } else { "" };
		foot.push(press(go).letter(letter).weight(Weight::Lead));
	}
	Ask {
		title: sheet.title.clone(),
		code: String::new(),
		detail: String::new(),
		step: sheet.step,
		left: sheet.left.clone(),
		back: sheet.back.clone().map(|back| Act::Click(vec![back])),
		parts,
		at,
		foot,
		goes,
		sheet: true,
		agent: true,
	}
}

/// The folders agents and shells work in, the new agent's first choice the
/// one in front.
pub fn folders(app: &Tern) -> Vec<Folder> {
	let s = &app.session;
	let start = s.start_dir();
	let mut paths = vec![start];
	for pane in &s.panes {
		if pane.dir.host.is_none() && !paths.contains(&pane.dir.path) {
			paths.push(pane.dir.path.clone());
		}
	}
	paths.truncate(6);
	let picked = app.duo.folder.min(paths.len().saturating_sub(1));
	paths
		.into_iter()
		.enumerate()
		.map(|(at, path)| {
			let name = path
				.file_name()
				.map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned());
			let place = path.parent().map_or_default(crate::session::display_path);
			Folder { path, name, place, picked: at == picked }
		})
		.collect()
}

fn foot(app: &Tern, chosen: Option<&Chip>, pad: &Pad) -> Vec<Button> {
	let duo = &app.duo;
	match duo.voice.phase() {
		Phase::Leaving(_) => {
			return vec![
				Button::tap(tr!("duo.foot.take_back"), Act::TakeBack)
					.icon(Icon::Undo)
					.letter("B")
					.weight(Weight::Drains),
			];
		},
		Phase::Listening { held: false, .. } => {
			return vec![
				Button::tap(tr!("duo.foot.cancel"), Act::Cancel)
					.icon(Icon::X)
					.letter("B"),
				Button::tap(tr!("duo.foot.done"), Act::Press(Whom::Here))
					.icon(Icon::Check)
					.letter("A")
					.weight(Weight::Lead),
			];
		},
		_ => {},
	}
	match pad {
		Pad::Connect(tailnet::Finds::Nothing) => vec![
			Button::tap(tr!("duo.foot.paste_link"), Act::Paste)
				.icon(Icon::Link)
				.letter("A")
				.weight(Weight::Lead),
		],
		Pad::Connect(finds) => {
			let label = if *finds == tailnet::Finds::Pick {
				tr!("tailnet.add")
			} else {
				tr!("tailnet.sign_in")
			};
			vec![
				Button::tap(tr!("duo.foot.paste_link"), Act::Paste)
					.icon(Icon::Link)
					.letter("X"),
				Button::tap(label, Act::Tailnet)
					.icon(Icon::Globe)
					.letter("A")
					.weight(Weight::Lead),
			]
		},
		Pad::Returns(failed) => {
			let others =
				Button::tap(tr!("duo.prefs.computers"), Act::Open(Command::SwitchHost)).letter("X");
			if !failed {
				return vec![others];
			}
			let again = Button::tap(tr!("stage.link.retry_now"), Act::Reconnect);
			// Where there are agents, Y goes to the next one.
			let letter = if phone::greets(app) { "Y" } else { "" };
			vec![
				add().letter(letter),
				others,
				again.icon(Icon::Refresh).letter("A").weight(Weight::Lead),
			]
		},
		Pad::Tailnet(tail) => {
			let rows = !tail.screen.rows.is_empty();
			// The lead stands last, as everywhere on the foot.
			tail
				.screen
				.buttons
				.iter()
				.rev()
				.map(|button| step_button(button, rows))
				.collect()
		},
		Pad::Above => vec![
			Button::tap(tr!("duo.foot.close"), Act::Close)
				.icon(Icon::X)
				.letter("B"),
		],
		Pad::Draft(..) => {
			let fixes = !duo.voice.picked().is_empty();
			let talk = if fixes {
				tr!("duo.foot.say_again")
			} else {
				tr!("duo.foot.say_more")
			};
			let drop = if fixes {
				Button::tap(tr!("duo.foot.remove"), Act::Cut).icon(Icon::X)
			} else {
				Button::tap(tr!("duo.foot.discard"), Act::Discard).icon(Icon::Trash)
			};
			vec![
				drop.letter("X"),
				Button::talk(talk, Whom::Here),
				Button::tap(tr!("duo.foot.send"), Act::Send)
					.icon(Icon::Send)
					.letter("A")
					.weight(Weight::Lead),
			]
		},
		Pad::Board => vec![
			Button::talk(tr!("duo.foot.everyone"), Whom::Everyone),
			Button::tap(tr!("duo.foot.new_agent"), Act::Go(Scene::New)).icon(Icon::Plus),
		],
		Pad::New(_) => vec![Button::talk(tr!("duo.foot.what_to_do"), Whom::Here)],
		Pad::Changes(map) if map.files.is_empty() => Vec::new(),
		Pad::Changes(_) => vec![
			Button::talk(tr!("duo.foot.about_this"), Whom::Here),
			Button::say(tr!("duo.foot.explain"), tr!("duo.say.explain")).letter("Y"),
			Button::say(tr!("duo.foot.commit"), tr!("duo.say.commit")),
		],
		Pad::Ask(ask) if !ask.agent => ask.foot.clone(),
		Pad::Ask(ask) => {
			// Where the pad itself listens, no button has to.
			let listens = ask.parts.iter().any(|part| matches!(part, Part::Words(_)));
			let talk = (!listens).then(|| Button::talk(tr!("duo.foot.answer"), Whom::Here));
			let mut foot: Vec<Button> = talk.into_iter().chain(ask.foot.iter().cloned()).collect();
			if foot.len() < 3 && super::next(app).is_some() {
				foot.push(
					Button::tap(tr!("duo.foot.next"), Act::Next)
						.icon(Icon::ArrowRight)
						.letter("Y"),
				);
			}
			foot
		},
		Pad::Setup(_) if duo.scene == Scene::New => Vec::new(),
		Pad::Talk | Pad::Setup(_) => replies(app, chosen),
	}
}

/// The foot's button for `button` of a flow step: the lead is A, unless
/// rows show, where A picks one; Link is X, Another Y, Close and Back B.
fn step_button(button: &tailnet::Button, rows: bool) -> Button {
	let lead = button.lead && !rows;
	let letter = match button.does {
		tailnet::Does::Link => "X",
		tailnet::Does::Another => "Y",
		tailnet::Does::Close | tailnet::Does::Back => "B",
		_ if lead => "A",
		_ => "",
	};
	let step = Button::tap(&button.label, Act::Step(button.does)).letter(letter);
	let step = match button.icon {
		Some(icon) => step.icon(icon),
		None => step,
	};
	if lead {
		step.weight(Weight::Lead)
	} else {
		step
	}
}

/// What is likely said to the chosen agent next.
fn replies(app: &Tern, chosen: Option<&Chip>) -> Vec<Button> {
	let new = || Button::tap(tr!("duo.foot.new_agent"), Act::Go(Scene::New)).icon(Icon::Plus);
	let Some(chip) = chosen else {
		return vec![new()];
	};
	let pane = chip.pane.and_then(|id| app.session.pane(id));
	if chip.card.program == Program::Carly {
		return vec![
			Button::say(tr!("duo.foot.catch_up"), tr!("duo.say.catch_up")),
			Button::say(tr!("duo.foot.whats_next"), tr!("duo.say.whats_next")),
		];
	}
	if pane.is_none_or(agents::exited) {
		return vec![new()];
	}
	let test = Button::say(tr!("duo.foot.run_tests"), tr!("duo.say.run_tests"));
	let mut out = match chip.group {
		Group::Working => vec![
			Button::tap(tr!("duo.foot.stop"), Act::Stop)
				.icon(Icon::Stop)
				.letter("X"),
			test,
			Button::say(tr!("duo.foot.commit_after"), tr!("duo.say.commit_after")),
		],
		Group::Failed => vec![
			Button::say(tr!("duo.foot.try_again"), tr!("duo.say.try_again")),
			Button::say(tr!("duo.foot.what_failed"), tr!("duo.say.what_failed")),
		],
		_ => vec![
			Button::say(tr!("duo.foot.go_on"), tr!("duo.say.go_on")),
			test,
			Button::say(tr!("duo.foot.commit"), tr!("duo.say.commit")),
		],
	};
	// A question put off waits for the user to come back to it.
	if let Some(Question::Sheet(Sheet { parked: true, go: Some(show), .. })) =
		chip.pane.and_then(|pane| question(app, pane))
	{
		let show = Button::tap(tr!("duo.foot.question"), Act::Click(vec![show.click]));
		out.truncate(2);
		out.insert(0, show.letter("A").weight(Weight::Lead));
	}
	out
}

fn said(app: &Tern, chips: &[Chip]) -> Said {
	let duo = &app.duo;
	let stage = match duo.voice.phase() {
		Phase::Idle => return Said::default(),
		Phase::Listening { open: false, .. } => Stage::Opening,
		Phase::Listening { held: true, .. } => Stage::Held,
		Phase::Listening { .. } => Stage::Locked,
		Phase::Settling => Stage::Settling,
		Phase::Leaving(_) => Stage::Leaving,
		Phase::Draft => Stage::Draft,
	};
	let reads = duo.voice.reads();
	let means = if stage.listens() {
		String::new()
	} else {
		super::meaning(app, &reads.concat())
	};
	let about = duo.about.as_ref().map_or_default(About::label);
	Said { stage, reads, to: addressee(app, chips), means, about }
}

/// Who hears the message being said.
fn addressee(app: &Tern, chips: &[Chip]) -> String {
	let name = |pane: u64| {
		let chip = chips.iter().find(|chip| chip.pane == Some(pane));
		chip.map_or_default(|chip| chip.name.clone())
	};
	match &app.duo.to {
		To::Agents(panes) => {
			if let [pane] = panes[..] {
				name(pane)
			} else {
				tr!("duo.to.agents", count = panes.len())
			}
		},
		To::Ask(asked) => name(asked.pane()),
		To::Carly => Program::Carly.label().to_owned(),
		To::New(path) => {
			let folder = path
				.file_name()
				.unwrap_or(path.as_os_str())
				.to_string_lossy();
			tr!("duo.to.new_agent", folder = folder.as_ref())
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{session::Session, settings::Settings};

	#[test]
	fn the_pad_points_at_the_computer_drawn_not_the_first_of_its_name() {
		crate::i18n::init();
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let run = |app: &mut Tern, script: tailnet::Script| script.run(app).expect("a staged step");
		let spark =
			|ip: &str| tailnet::Script::Machine("spark".into(), "linux".into(), ip.into(), false);
		run(&mut app, tailnet::Script::On("me@example.com".into(), "a.ts.net".into()));
		run(&mut app, spark("192.0.2.1"));
		run(&mut app, tailnet::Script::Add("you@work.example".into(), "b.ts.net".into(), None));
		run(&mut app, spark("192.0.2.5"));

		app.duo.cursor = Some(0);
		let first = tail(&mut app).expect("the flow is open");
		app.duo.cursor = Some(1);
		let second = tail(&mut app).expect("the flow is open");
		let (a, b) = (first.machine.expect("a computer"), second.machine.expect("a computer"));
		assert_eq!((a.account, b.account), (1, 2));
		let named = |who: Option<String>| tailnet::called("spark", who.as_deref());
		assert_ne!(named(first.who), named(second.who), "the upper screen names them apart");
	}
}
