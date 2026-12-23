//! The lower screen: a document of its own that draws the [`Feed`] and sends
//! back what is touched.
//!
//! From the hinge down: the waveform ([`super::wave`]), the agents with the
//! board, the changes and a new agent beside them, the pad, and the buttons
//! of the moment. Everything here is reached with a thumb, so nothing is
//! under 44 px.
//!
//! **Fingers** ([`Finger`]). What talks is held, not tapped: the pad and the
//! foot's talk button listen from the touch on, the board's keys and a
//! draft's words once the finger stays ([`TAP_MS`]), a tap being theirs and
//! a finger moving on scrolling them. A light follows the finger while it
//! listens. Slid up, it can let go and talk on; slid left, letting go drops
//! what was said; on the board it gathers the agents it passes.

use std::rc::Rc;

use stencil_i18n::tr;
use stencil_kit::Theme;
use stencil_math::Vec2;
use stencil_ui::{
	Document, Event, EventKind, NodeId, PointerButton, Preferences, ScrollBlock, Sheet, TimerId,
	sheet, ui,
};
use stencil_window::{Doc, Extensions, Opening, Shared, Wake, WindowOptions, system::SpeechAccess};
use tern_icons::Icon;
use tern_surface::review::{FileMap, RunKind};

use super::{
	super::{
		THEMES, Tern,
		deck::{self, Deck},
		standing::Group,
		tailnet::{Finds, Kind},
		theme_picker,
	},
	Link, Scene,
	feed::{
		Act, Ask, Button, Chip, Does, Feed, Look, Map, Mark, Pad, Part, Stage, Tail, Weight, Whom,
		Word,
	},
	upper::columns,
	voice::TAP_MS,
	wave::Hinge,
};
use crate::program::Program;

const LOWER: Sheet = sheet!("../../../styles/duo-lower.css", effects);

/// How far a finger slides up to let go and talk on, and left to drop what
/// was said (px).
const LOCK_PX: f32 = 64.0;
const DROP_PX: f32 = 96.0;
/// The size the lower screen opens at where no second screen gives it one
/// (px): a 4.2-inch panel's.
const SIZE: stencil_math::Size = stencil_math::Size::new(640.0, 480.0);

/// The lower screen's document, for the window to open ([`super::Screens`]).
pub(super) fn opening(link: Shared<Link>) -> Opening {
	let options = WindowOptions {
		title: "Tern".to_owned(),
		size: SIZE,
		min_size: stencil_math::Size::new(320.0, 240.0),
		..WindowOptions::default()
	};
	Opening::new(super::LOWER, options, Lower::new(link), Extensions::default())
}

/// The document.
struct Lower {
	ui:    Document,
	link:  Shared<Link>,
	/// What it shows.
	shown: Option<Rc<Feed>>,
	/// `.dl`, and the waveform in it.
	root:  NodeId,
	wave:  NodeId,
}

impl Lower {
	fn new(link: Shared<Link>) -> Self {
		let mut ui = <Tern as stencil_window::App>::new_ui();
		ui.sync_locale();
		stencil_kit::install(&mut ui, &[&stencil_theme_geist::GEIST, &stencil_theme_geist::PRODUCT]);
		// Session icons may be Nerd Fonts glyphs.
		stencil_termview::add_symbols(&mut ui.fonts);
		stencil_kit::add_sheets(&mut ui, &[THEMES, LOWER]);
		let body = ui.body();
		let mut wave = NodeId::default();
		let root = ui!(retain &mut ui, body =>
			<div class="dl">
				<div ref={&mut wave} class="dl-wave" aria-hidden="true"/>
				<div class="dl-in"/>
			</div>
		);
		ui.set_painted(wave, Hinge::new(true));
		// What a finger is on may be drawn away under it; the root still hears
		// it move and lift.
		let html = ui.root();
		ui.on(html, EventKind::PointerMove, moved);
		ui.on(html, EventKind::PointerUp, up);
		ui.on(html, EventKind::PointerCancel, canceled);
		let sends = link.clone();
		ui.on_action::<Act>(root, move |_, act| {
			sends.update(|link| link.acts.push(act.clone()));
			true
		});
		let mut lower = Self { ui, link, shown: None, root, wave };
		lower.sync();
		lower
	}

	/// Shows what the window shared last.
	fn sync(&mut self) {
		let (feed, level) = {
			let link = self.link.borrow();
			(Rc::clone(&link.feed), link.level)
		};
		let now = self.ui.now;
		if feed.said.stage.listens() {
			self
				.ui
				.update_painted::<Hinge, _>(self.wave, |wave| wave.hear(level, now));
			self
				.ui
				.style(self.root)
				.var("--dl-disc", 0.16f32.mul_add(level, 1.0))
				.var("--dl-glow", 0.5f32.mul_add(level, 0.8));
		}
		if self
			.shown
			.as_ref()
			.is_some_and(|shown| Rc::ptr_eq(shown, &feed))
		{
			return;
		}
		let before = self.shown.replace(Rc::clone(&feed));
		if before
			.as_ref()
			.is_none_or(|before| before.look != feed.look)
		{
			wear(&mut self.ui, before.as_ref().map(|before| &before.look), &feed.look);
		}
		let open = feed.said.stage.listens();
		self
			.ui
			.update_painted::<Hinge, _>(self.wave, |wave| wave.open(open));
		render(&mut self.ui, self.root, &feed);
		self.reveal(before.as_deref(), &feed);
	}

	/// Scrolls what was just chosen or stepped to into view.
	fn reveal(&mut self, before: Option<&Feed>, feed: &Feed) {
		let moved = |get: fn(&Feed) -> Option<usize>| before.is_none_or(|b| get(b) != get(feed));
		if moved(|feed| feed.chosen) {
			// The one after it first, which keeps it clear of the edge's fade.
			self.show_node(".dl-chip.on + .dl-chip");
			self.show_node(".dl-chip.on");
		}
		if moved(|feed| feed.cursor) {
			self.show_node(".cur");
		}
		if moved(|feed| match &feed.pad {
			Pad::Changes(Map { view: Some((file, ..)), .. }) => Some(*file),
			_ => None,
		}) {
			self.show_node(".dl-file.on");
		}
	}

	fn show_node(&mut self, selector: &str) {
		let found = self
			.ui
			.query_all_in(self.root, selector)
			.unwrap_or_default();
		if let Some(&node) = found.first() {
			self.ui.scroll_into_view(node, ScrollBlock::Nearest);
		}
	}
}

impl Doc for Lower {
	fn ui(&mut self) -> &mut Document {
		&mut self.ui
	}

	fn waker(&mut self, wake: Wake) {
		self.link.watch(wake);
	}

	fn refresh(&mut self) {
		self.sync();
	}

	fn tick(&mut self, _: f64) -> bool {
		self.sync();
		false
	}

	/// It wears the window's look, which may not be the system's.
	fn preferences(&mut self, system: Preferences) -> Preferences {
		let worn = self.ui.preferences();
		Preferences { dark: worn.dark, reduce_motion: worn.reduce_motion, ..system }
	}

	fn locale_changed(&mut self) {
		self.ui.sync_locale();
		self.shown = None;
		self.sync();
	}
}

/// Dresses the document as the window is dressed.
fn wear(ui: &mut Document, worn: Option<&Look>, look: &Look) {
	let theme = if look.dark { Theme::Dark } else { Theme::Light };
	theme.apply(ui);
	let preferences = ui.preferences();
	ui.set_preferences(Preferences { dark: look.dark, reduce_motion: look.still, ..preferences });
	if let Some(variant) = &look.variant {
		let worn = worn.and_then(|worn| worn.sheet.as_deref());
		theme_picker::wear(ui, variant, worn, look.sheet.as_deref());
	}
	let root = ui.root();
	ui.style(root).var("--tn-zoom", look.zoom);
}

// ------------------------------------------------------------ drawing

fn render(doc: &mut Document, root: NodeId, feed: &Feed) {
	let stage = feed.said.stage;
	doc.patch_attr(root, "data-scene", feed.scene.key());
	doc.patch_attr(root, "data-stage", stage.key());
	doc.toggle_class(root, "letters", feed.letters);
	let inside = doc.children(root)[1];
	let agents = feed.chips.iter().any(|chip| chip.pane.is_some());
	let board = feed.scene.overall();
	// The board's keys are the agents, so only Carly stands beside it.
	let chips = feed
		.chips
		.iter()
		.enumerate()
		.filter(|(_, chip)| !board || chip.card.program == Program::Carly);
	let chosen = feed
		.chosen
		.filter(|_| matches!(feed.scene, Scene::Talk | Scene::Changes));
	// The flow has the pad, and the agents wait.
	let waits = feed.connects || matches!(feed.pad, Pad::Tailnet(_));
	ui!(patch doc, inside =>
		<div>
			if !waits {
				<div class="dl-strip">
					<div class="dl-chips" role="tablist" aria-label={tr!("duo.strip.agents")}>
						for (at, chip) in chips, key = chip.pane.unwrap_or(0) {
							<button class="dl-chip" type="button" role="tab" class:on={chosen == Some(at)}
								aria-selected={aria(chosen == Some(at))} aria-label={spoken(chip)}
								on:click={chip.pane.map_or(Act::Carly, Act::Show)}>
								<span class="dl-chip-ic" aria-hidden="true">{deck::IconStack(&tile(chip))}</span>
								<span class="dl-chip-n">{&chip.name}</span>
							</button>
						}
						if board {
							<span class="dl-sum">{standing(feed)}</span>
						}
					</div>
					<div class="dl-tools">
						for (scene, icon, name) in tools(board), key = scene.key() {
							<button class="dl-tool" type="button" class:on={feed.scene == scene}
								aria-label={name} aria-pressed={aria(feed.scene == scene)} disabled={scene != Scene::New && !agents}
								on:click={Act::Go(if feed.scene == scene { Scene::Talk } else { scene })}><i:{icon}/></button>
						}
					</div>
				</div>
			}
			{|doc, parent| pad(doc, parent, feed)}
			if !feed.foot.is_empty() {
				{|doc, parent| foot(doc, parent, feed)}
			}
		</div>
	);
}

/// `on` as an ARIA state.
const fn aria(on: bool) -> &'static str {
	if on { "true" } else { "false" }
}

/// How the agents stand, all together.
fn standing(feed: &Feed) -> String {
	let count = |group| {
		let agents = feed.chips.iter().filter(|chip| chip.pane.is_some());
		agents.filter(|chip| chip.group == group).count()
	};
	let (waiting, failed, working) =
		(count(Group::Waiting), count(Group::Failed), count(Group::Working));
	let mut parts = Vec::new();
	if waiting > 0 {
		parts.push(tr!("duo.board.waiting", count = waiting));
	}
	if failed > 0 {
		parts.push(tr!("duo.board.failed", count = failed));
	}
	if working > 0 {
		parts.push(tr!("duo.board.working", count = working));
	}
	if parts.is_empty() {
		return tr!("duo.board.quiet").into_owned();
	}
	parts.join(" · ")
}

/// The scenes beside the agents; the settings beside the `board`.
fn tools(board: bool) -> impl Iterator<Item = (Scene, Icon, std::borrow::Cow<'static, str>)> {
	let settings = board.then(|| (Scene::Settings, Icon::Gear, tr!("duo.prefs.title")));
	settings.into_iter().chain([
		(Scene::Board, Icon::Grid, tr!("duo.strip.board")),
		(Scene::Changes, Icon::Diff, tr!("duo.strip.changes")),
		(Scene::New, Icon::Plus, tr!("duo.foot.new_agent")),
	])
}

fn tile(chip: &Chip) -> Deck {
	Deck { cards: vec![chip.card], ..Deck::default() }
}

/// What an agent's chip and key say to assistive technology.
fn spoken(chip: &Chip) -> String {
	let mut out = chip.name.clone();
	for part in [&chip.title, chip.standing().as_ref(), &chip.at] {
		if !part.is_empty() {
			out.push_str(", ");
			out.push_str(part);
		}
	}
	out
}

/// The pad: one of its views at a time, kept while it is the same one so a
/// finger on it stays on it, and over it what just happened, which the talk
/// pad says itself.
fn pad(doc: &mut Document, parent: NodeId, feed: &Feed) -> NodeId {
	let note = feed
		.note
		.as_ref()
		.filter(|_| !matches!(feed.pad, Pad::Talk));
	ui!(retain doc, parent =>
		<div class="dl-pads">
			{|doc, parent| view(doc, parent, feed)}
			if let Some((well, note)) = note {
				<div class="dl-note" class:bad={!well} role="status">{note}</div>
			}
		</div>
	)
}

fn view(doc: &mut Document, parent: NodeId, feed: &Feed) -> NodeId {
	match &feed.pad {
		Pad::Connect(finds) => {
			let detail = match finds {
				Finds::Nothing => tr!("duo.pad.connect_detail"),
				Finds::SignIn => tr!("duo.pad.connect_tailnet_detail"),
				Finds::Pick => tr!("duo.pad.connect_pick_detail"),
			};
			ui!(retain doc, parent =>
				<div class="dl-pad dl-still">
					<div class="dl-mid">
						<span class="dl-disc"><i:laptop/></span>
						<span class="dl-lead">{tr!("duo.pad.connect")}</span>
						<span class="dl-sub">{detail}</span>
					</div>
				</div>
			)
		},
		Pad::Returns(true) => still(doc, parent, Icon::X, None, false, true),
		Pad::Returns(false) => still(doc, parent, Icon::Laptop, None, true, false),
		Pad::Tailnet(tail) => tailnet(doc, parent, feed, tail),
		Pad::Above => ui!(retain doc, parent =>
			<div class="dl-pad dl-still">
				<div class="dl-mid">
					<span class="dl-disc"><i:arrow-up/></span>
					<span class="dl-lead">{tr!("duo.pad.above")}</span>
					<span class="dl-sub">{tr!("duo.pad.above_detail")}</span>
				</div>
			</div>
		),
		Pad::Setup(lacks) => setup(doc, parent, *lacks),
		Pad::Talk => {
			let chip = feed.chosen.map(|at| &feed.chips[at]);
			let (rest, sub) = match &feed.away {
				Some(away) => (
					tr!("stage.link.reconnecting_to", w_name = away.name.as_str()),
					tr!("duo.pad.waits").into_owned(),
				),
				None => (tr!("duo.pad.hold").into_owned(), chip.map_or_default(doing)),
			};
			let rest = feed.note.as_ref().map_or(rest, |(_, note)| note.clone());
			talk(doc, parent, "dl-pad dl-talk", feed, (rest, sub))
		},
		Pad::Ask(ask) => asks(doc, parent, feed, ask),
		Pad::Board => board(doc, parent, feed),
		Pad::Changes(map) => changes(doc, parent, map),
		Pad::New(folders) => ui!(retain doc, parent =>
			<div class="dl-pad dl-new">
				<span class="dl-cap">{tr!("duo.pad.where")}</span>
				<div class="dl-folders" role="radiogroup" aria-label={tr!("duo.pad.where")}>
					for (at, folder) in folders.iter().enumerate(), key = folder.path.clone() {
						<button class="dl-folder" type="button" role="radio" class:on={folder.picked}
							aria-checked={aria(folder.picked)} on:click={Act::Folder(at)}>
							<i:folder/>
							<span class="dl-folder-n">{&folder.name}</span>
							<span class="dl-folder-p">{&folder.place}</span>
						</button>
					}
				</div>
			</div>
		),
		Pad::Draft(words, others) => draft(doc, parent, words, others, &feed.said.to),
	}
}

/// What touching `button` does.
fn tap(button: &Button) -> Act {
	match &button.does {
		Does::Tap(act) => act.clone(),
		Does::Talk(whom) => Act::Press(*whom),
	}
}

/// How many rows of a list show whole before the one that is cut in half,
/// which says there are more.
const FIT: usize = 5;

/// What a still step says here, in one line, when there is something to
/// do on this screen: its words are on the upper one.
fn hint(tail: &Tail) -> Option<std::borrow::Cow<'static, str>> {
	let screen = &tail.screen;
	if screen.field.is_some() {
		return Some(tr!("tailnet.above"));
	}
	match screen.kind {
		Kind::SignIn if screen.code.is_some() => Some(tr!("duo.tailnet.or_sign_in")),
		Kind::Approval => Some(tr!("duo.tailnet.on_its_own")),
		Kind::Joining => Some(tr!("duo.tailnet.sets_up")),
		Kind::Confirm => Some(tr!("duo.tailnet.or_confirm")),
		_ => None,
	}
}

/// A pad beside a page that has the words: only its glyph, in a ring while
/// something is `busy` and red once it `failed`, and at most one line.
fn still(
	doc: &mut Document,
	parent: NodeId,
	icon: Icon,
	hint: Option<std::borrow::Cow<'static, str>>,
	busy: bool,
	failed: bool,
) -> NodeId {
	ui!(retain doc, parent =>
		<div class="dl-pad dl-still dl-lone" class:busy={busy} class:fail={failed}>
			<div class="dl-mid">
				<span class="dl-disc"><i:{icon}/></span>
				if let Some(hint) = hint {
					<span class="dl-sub">{hint}</span>
				}
			</div>
		</div>
	)
}

/// A step of the Tailscale flow: its computers or account names as rows,
/// else a [`still`] pad. Its title, sentence, code and field are on the
/// upper screen.
fn tailnet(doc: &mut Document, parent: NodeId, feed: &Feed, tail: &Tail) -> NodeId {
	let screen = &tail.screen;
	if screen.rows.is_empty() {
		// While the link to sign in at is awaited something runs, though the
		// flow does not say so.
		let waits = screen.kind == Kind::SignIn && screen.code.is_none();
		let busy = !screen.bad && (screen.busy || waits);
		return still(doc, parent, tail.mark(), hint(tail), busy, screen.bad);
	}
	ui!(retain doc, parent =>
		<div class="dl-pad dl-ask dl-tn" class:few={screen.rows.len() <= 3} class:long={screen.rows.len() > FIT}>
			<div class="dl-q">
				<div class="dl-q-x">
					<span class="dl-q-t">{&screen.title}</span>
					if !screen.detail.is_empty() {
						<span class="dl-q-d">{&screen.detail}</span>
					}
				</div>
			</div>
			<div class="dl-rows">
				for (at, row) in screen.rows.iter().enumerate(), key = at {
					<div class="dl-part row">
						<button class="dl-row" type="button" class:dim={row.dim}
							class:cur={feed.letters && feed.cursor == Some(at)} on:click={Act::Computer(at, tail.drawn.get(at).cloned())}>
							<i:{row.icon}/>
							<span class="dl-row-x">
								<span class="dl-row-l">{&row.label}</span>
								<span class="dl-row-d">{&row.detail}</span>
							</span>
							if at == tail.at {
								<span class="dl-letter" aria-hidden="true">"A"</span>
							}
						</button>
					</div>
				}
			</div>
		</div>
	)
}

fn setup(doc: &mut Document, parent: NodeId, lacks: SpeechAccess) -> NodeId {
	let (lead, sub, ask) = match lacks {
		SpeechAccess::NoRecognizer => (
			tr!("duo.setup.no_recognizer"),
			tr!("duo.setup.no_recognizer_detail"),
			Some(tr!("duo.setup.get_one")),
		),
		SpeechAccess::Microphone => (
			tr!("duo.setup.microphone"),
			tr!("duo.setup.microphone_detail"),
			Some(tr!("duo.setup.allow")),
		),
		SpeechAccess::RecognizerMicrophone => (
			tr!("duo.setup.recognizer"),
			tr!("duo.setup.recognizer_detail"),
			Some(tr!("duo.setup.open_settings")),
		),
		SpeechAccess::Unsupported | SpeechAccess::Ready => {
			(tr!("duo.setup.unsupported"), tr!("duo.setup.unsupported_detail"), None)
		},
	};
	ui!(retain doc, parent =>
		<div class="dl-pad dl-still">
			<div class="dl-mid">
				<span class="dl-disc"><i:mic/></span>
				<span class="dl-lead">{lead}</span>
				<span class="dl-sub">{sub}</span>
				if let Some(ask) = ask {
					<button class="dl-go" type="button" on:click={Act::Setup}>{ask}</button>
				}
			</div>
		</div>
	)
}

/// What an agent waits on, over the answers it takes.
fn asks(doc: &mut Document, parent: NodeId, feed: &Feed, ask: &Ask) -> NodeId {
	let mut rows = 0;
	let parts: Vec<(usize, usize, &Part)> = ask
		.parts
		.iter()
		.enumerate()
		.map(|(i, part)| {
			let at = rows;
			rows += usize::from(matches!(part, Part::Row(_)));
			(i, at, part)
		})
		.collect();
	let step = ask.step.map(|(at, count)| format!("{at}/{count}"));
	ui!(retain doc, parent =>
		<div class="dl-pad dl-ask" class:few={rows <= 3} class:long={rows > FIT}>
			<div class="dl-q" class:paged={ask.back.is_some()}>
				if let Some(back) = &ask.back {
					<button class="dl-q-b" type="button" aria-label={tr!("duo.pad.back")}
						on:click={back.clone()}><i:back/></button>
				}
				<div class="dl-q-x">
					<span class="dl-q-t">{&ask.title}</span>
					if !ask.code.is_empty() {
						<span class="dl-q-c">{&ask.code}</span>
					}
					if !ask.detail.is_empty() {
						<span class="dl-q-d">{&ask.detail}</span>
					}
				</div>
				<span class="dl-q-n">{&ask.left}</span>
				<span class="dl-q-n">{step}</span>
			</div>
			<div class="dl-rows">
				for (i, at, part) in parts, key = i {
					<div class="dl-part" class:cap={matches!(part, Part::Caption(_))} class:row={matches!(part, Part::Row(_))}>
						if let Part::Caption(text) = part {
							<span class="dl-cap">{text}</span>
						}
						if let Part::Row(row) = part {
							<button class="dl-row" type="button" class:lead={row.button.weight == Weight::Lead}
								class:cur={feed.letters && feed.cursor == Some(at)}
								role={row.mark.map_or("button", |mark| match mark {
									Mark::One(_) => "radio",
									Mark::Many(_) => "checkbox",
								})}
								aria-checked={aria(matches!(row.mark, Some(Mark::One(true) | Mark::Many(true))))}
								on:click={tap(&row.button)}>
								if let Some(mark) = row.mark {
									<span class="dl-mark" class:many={matches!(mark, Mark::Many(_))}
										class:on={matches!(mark, Mark::One(true) | Mark::Many(true))} aria-hidden="true"><i:check/></span>
								}
								<span class="dl-row-x">
									<span class="dl-row-l">{&row.button.label}</span>
									<span class="dl-row-d">{&row.detail}</span>
								</span>
								if let Some(icon) = row.button.icon {
									<i:{icon}/>
								}
								<span class="dl-letter" aria-hidden="true">{row.button.letter}</span>
							</button>
						}
						if let Part::Words(text) = part {
							{|doc, parent| {
								let rest = if text.is_empty() {
									tr!("duo.pad.say_answer").into_owned()
								} else {
									text.clone()
								};
								talk(doc, parent, "dl-says dl-talk", feed, (rest, String::new()))
							}}
						}
					</div>
				}
			</div>
		</div>
	)
}

/// Somewhere that listens while it is held, at `rest` a line over another.
fn talk(
	doc: &mut Document,
	parent: NodeId,
	class: &'static str,
	feed: &Feed,
	rest: (String, String),
) -> NodeId {
	let said = &feed.said;
	let (lead, sub) = match said.stage {
		Stage::Idle | Stage::Draft => rest,
		Stage::Opening => (tr!("duo.pad.opening").into_owned(), String::new()),
		Stage::Held => (tr!("duo.pad.listening").into_owned(), String::new()),
		Stage::Locked => (tr!("duo.pad.listening").into_owned(), tr!("duo.pad.locked").into_owned()),
		Stage::Settling => (tr!("duo.pad.settling").into_owned(), String::new()),
		Stage::Leaving => (tr!("duo.pad.leaving", to = said.to.as_str()), String::new()),
	};
	let bad = said.stage == Stage::Idle && matches!(feed.note, Some((false, _)));
	ui!(retain doc, parent =>
		<div class={class} class:bad={bad} role="button" tabindex="0"
			aria-label={tr!("duo.pad.hold")} on:click={|doc, ev| clicked(doc, ev, Whom::Here)}
			on:pointerdown={|doc, ev| down(doc, ev, Act::Press(Whom::Here), None)}>
			<span class="dl-halo" aria-hidden="true"/>
			<div class="dl-mid">
				<span class="dl-disc"><i:mic/></span>
				<span class="dl-lead" role="status">{lead}</span>
				<span class="dl-sub">{sub}</span>
			</div>
			// Where a finger that listens can slide: seen only while one does.
			<div class="dl-slides" aria-hidden="true">
				<span class="dl-slide up"><i:lock/><span>{tr!("duo.pad.slide_up")}</span></span>
				<span class="dl-slide left"><i:x/><span>{tr!("duo.pad.slide_left")}</span></span>
			</div>
		</div>
	)
}

/// What an agent is up to, on one line: at rest, what it said last.
fn doing(chip: &Chip) -> String {
	match (chip.head.as_str(), chip.line.as_str()) {
		(head, "") => head.to_owned(),
		(_, line) if matches!(chip.group, Group::Idle | Group::Done) => line.to_owned(),
		(head, line) => format!("{head} · {line}"),
	}
}

/// Every agent, each a key: tapped it shows, held it listens for it.
fn board(doc: &mut Document, parent: NodeId, feed: &Feed) -> NodeId {
	let agents = || {
		feed
			.chips
			.iter()
			.enumerate()
			.filter_map(|(at, chip)| Some((at, chip.pane?, chip)))
	};
	let count = agents().count();
	ui!(retain doc, parent =>
		<div class="dl-pad">
			<div class="dl-board" style:--dl-cols={columns(count)}>
				for (at, pane, chip) in agents(), key = pane {
					<div class="dl-key" role="button" tabindex="0" data-pane={pane.to_string()} data-group={chip.group.key()}
						class:cur={feed.letters && feed.cursor.or(feed.chosen) == Some(at)}
						class:hears={chip.hears} aria-label={spoken(chip)} on:click={Act::Show(pane)}
						on:pointerdown={move |doc, ev| down(doc, ev, Act::Press(Whom::Agent(pane)), Some(Act::Show(pane)))}>
						<span class="dl-key-ic" aria-hidden="true">{deck::IconStack(&tile(chip))}</span>
						<span class="dl-key-n">{&chip.name}</span>
						<span class="dl-key-s">{chip.standing()}</span>
					</div>
				}
			</div>
		</div>
	)
}

/// The least a file's track takes of the pad's width, for a thumb.
const LEAST: f32 = 0.34;

/// The changed files as tracks from their first line to their last, each as
/// long as its file is beside the longest, the view a lens on them.
fn changes(doc: &mut Document, parent: NodeId, map: &Map) -> NodeId {
	let files = std::sync::Arc::as_ptr(&map.files).addr();
	let lines = |file: &FileMap| file.runs.iter().map(|run| run.lines).sum::<u32>() as f32;
	let longest = map.files.iter().map(lines).fold(1.0, f32::max);
	let tracks = map.files.iter().enumerate().map(|(at, file)| {
		let (folder, name) = file.path.rsplit_once('/').unwrap_or(("", &file.path));
		// By its root: a file ten times as long is some three times the track.
		let long = (lines(file) / longest).sqrt().max(LEAST);
		(at, file, folder, name, long, map.view.filter(|view| view.0 == at))
	});
	ui!(retain doc, parent =>
		<div class="dl-pad dl-map">
			if map.files.is_empty() {
				<div class="dl-mid">
					<span class="dl-disc"><i:diff/></span>
					<span class="dl-lead">{tr!("duo.pad.no_changes")}</span>
					<span class="dl-sub">{tr!("duo.pad.no_changes_detail")}</span>
				</div>
			}
			for (at, file, folder, name, long, lens) in tracks, key = file.path.clone() {
				<div class="dl-file" class:on={lens.is_some()}>
					<div class="dl-file-h">
						<span class="dl-file-n">{name}</span>
						<span class="dl-file-p">{folder}</span>
						<span class="dl-add">{(file.added > 0).then(|| format!("+{}", file.added))}</span>
						<span class="dl-del">{(file.removed > 0).then(|| format!("−{}", file.removed))}</span>
					</div>
					<div class="dl-track" role="slider" aria-label={&file.path} style:--dl-long={long}
						aria-valuenow={lens.map_or(0.0, |(_, from, _)| (from * 100.0).round())}
						data-gesture-drag="x"
						on:pointermove={move |doc, ev| {
							if doc.gesture_won(ev.current) {
								seek(doc, ev, at);
							}
						}}
						on:pointerup={move |doc, ev| {
							if ev.button == PointerButton::Primary {
								seek(doc, ev, at);
							}
						}}>
						<div class="dl-runs" memo={(files, at)}>
							for (i, run) in file.runs.iter().enumerate(), key = i {
								<i class={match run.kind {
									RunKind::Added => "a",
									RunKind::Removed => "d",
									RunKind::Context => "c",
									RunKind::Gap => "g",
								}} style:flex-grow={run.lines as f32}/>
							}
						</div>
						if let Some((_, from, to)) = lens {
							<span class="dl-lens" style:--dl-from={from} style:--dl-to={to}/>
						}
					</div>
				</div>
			}
		</div>
	)
}

/// Sends the diff where a finger is on file `file`'s track: the line under
/// it to the middle of the view.
fn seek(doc: &mut Document, ev: &Event, file: usize) {
	let track = doc.rect_now(ev.current).raw();
	let lens = doc
		.children(ev.current)
		.get(1)
		.map_or(0.0, |&lens| doc.rect_now(lens).raw().w);
	let at = ((ev.x - lens / 2.0 - track.x) / track.w.max(1.0)).clamp(0.0, 1.0);
	doc.emit(ev.current, Act::Seek(file, at));
}

/// A message taken back: who gets it, its words to pick or say again, and
/// what else it may have been.
fn draft(
	doc: &mut Document,
	parent: NodeId,
	words: &[Word],
	others: &[String],
	to: &str,
) -> NodeId {
	ui!(retain doc, parent =>
		<div class="dl-pad dl-draft">
			<span class="dl-cap">{tr!("duo.top.to", to = to)}</span>
			<div class="dl-words">
				for (at, word) in words.iter().enumerate(), key = at {
					<div class="dl-word" role="button" tabindex="0" class:on={word.picked} class:live={word.live}
						on:click={Act::Pick(at)}
						on:pointerdown={move |doc, ev| down(doc, ev, Act::Again(at), Some(Act::Pick(at)))}>{&word.text}</div>
				}
			</div>
			if !others.is_empty() {
				<div class="dl-others">
					<span class="dl-cap">{tr!("duo.pad.or")}</span>
					for (at, other) in others.iter().enumerate(), key = at {
						<button class="dl-other" type="button" on:click={Act::Choose(at)}>{other}</button>
					}
				</div>
			}
		</div>
	)
}

/// The buttons under the pad: a tap each, but for the one that talks.
fn foot(doc: &mut Document, parent: NodeId, feed: &Feed) -> NodeId {
	let buttons = feed.foot.iter().enumerate().map(|(at, button)| {
		let held = match button.does {
			Does::Talk(whom) => Some(whom),
			Does::Tap(_) => None,
		};
		(at, button, held, button.does.clone())
	});
	ui!(retain doc, parent =>
		<div class="dl-foot">
			for (at, button, held, does) in buttons, key = at {
				<button class="dl-btn" type="button" class:lead={button.weight == Weight::Lead}
					class:talks={held.is_some()}
					on:click={move |doc, ev| match &does {
						Does::Talk(whom) => clicked(doc, ev, *whom),
						Does::Tap(act) => {
							doc.emit(ev.current, act.clone());
						},
					}}
					on:pointerdown={move |doc, ev| {
						if let Some(whom) = held {
							down(doc, ev, Act::Press(whom), None);
						}
					}}>
					if button.weight == Weight::Drains {
						<i class="dl-drain" aria-hidden="true"/>
					}
					if let Some(icon) = button.icon {
						<i:{icon}/>
					}
					<span class="dl-btn-l">{&button.label}</span>
					if feed.letters && !button.letter.is_empty() {
						<span class="dl-letter" aria-hidden="true">{button.letter}</span>
					}
				</button>
			}
		</div>
	)
}

// ------------------------------------------------------------ fingers

/// A finger on something that talks (the document root's state).
struct Finger {
	/// Its pointer's id: another finger beside it changes nothing.
	id:     u32,
	/// What it is on.
	node:   NodeId,
	/// Where it went down.
	from:   Vec2,
	/// What it does held.
	press:  Act,
	/// What it does let go before that.
	tap:    Option<Act>,
	/// Tells a tap from holding.
	stays:  Option<TimerId>,
	/// Talk is pressed.
	talks:  bool,
	/// It slid up: talk stays pressed without it.
	locked: bool,
	/// It slid left: let go, what was said is dropped.
	drops:  bool,
}

/// `.dl`.
fn shell(doc: &Document) -> NodeId {
	doc.children(doc.body())[0]
}

/// The finger `ev` is of, when it is the one a pad has.
fn finger<'a>(doc: &'a mut Document, ev: &Event) -> Option<&'a mut Finger> {
	let root = doc.root();
	doc.state_mut::<Finger>(root)
		.filter(|finger| finger.id == ev.pointer.id)
}

/// A finger goes down on `ev.current`: talk is pressed (`press`), at once or
/// once the finger stays, `tap` being what it does otherwise.
fn down(doc: &mut Document, ev: &mut Event, press: Act, tap: Option<Act>) {
	let root = doc.root();
	if ev.button != PointerButton::Primary || doc.state::<Finger>(root).is_some() {
		return;
	}
	ev.stop();
	let node = ev.current;
	// The finger says it all: no click follows it.
	doc.deny_click();
	light(doc, node, ev);
	let talks = tap.is_none();
	if talks {
		// Moved, it scrolls nothing; resting, it opens no menu.
		doc.set_pointer_capture(node);
		ev.prevent();
	}
	let stays = (!talks).then(|| {
		doc.after_for(node, TAP_MS, |doc| {
			let root = doc.root();
			let Some(finger) = doc.state_mut::<Finger>(root) else {
				return;
			};
			finger.stays = None;
			finger.talks = true;
			let (node, press) = (finger.node, finger.press.clone());
			doc.set_pointer_capture(node);
			tell(doc, press);
		})
	});
	if talks {
		tell(doc, press.clone());
	}
	let (id, from) = (ev.pointer.id, Vec2::new(ev.x, ev.y));
	let finger = Finger { id, node, from, press, tap, stays, talks, locked: false, drops: false };
	doc.set_state(root, finger);
}

/// Sends `act` to the window.
fn tell(doc: &mut Document, act: Act) {
	let shell = shell(doc);
	doc.emit(shell, act);
}

/// Lights pad `node` under the finger.
fn light(doc: &mut Document, node: NodeId, ev: &Event) {
	if !doc.contains(node) {
		return;
	}
	let pad = doc.rect_now(node).raw();
	let shell = shell(doc);
	let at = [ev.x - pad.x, ev.y - pad.y].map(|px| format!("{px}px"));
	doc.style(shell)
		.var("--dl-x", at[0].as_str())
		.var("--dl-y", at[1].as_str());
	doc.add_class(shell, "touched");
}

fn moved(doc: &mut Document, ev: &mut Event) {
	let Some(finger) = finger(doc, ev) else {
		return;
	};
	let by = Vec2::new(ev.x, ev.y) - finger.from;
	if !finger.talks || finger.locked {
		return;
	}
	let node = finger.node;
	if matches!(finger.press, Act::Press(Whom::Agent(_))) {
		// On the board the finger gathers agents instead.
		if let Some(pane) = key_at(doc, ev.x, ev.y) {
			tell(doc, Act::Also(pane));
		}
		return;
	}
	let drops = by.x < -DROP_PX;
	let turned = std::mem::replace(&mut finger.drops, drops) != drops;
	let locks = !drops && by.y < -LOCK_PX;
	finger.locked = locks;
	light(doc, node, ev);
	let shell = shell(doc);
	if turned {
		doc.toggle_class(shell, "drops", drops);
	}
	if locks {
		doc.remove_class(shell, "touched");
		tell(doc, Act::Lock);
	}
}

/// The agent whose key is at viewport point (`x`, `y`).
fn key_at(doc: &Document, x: f32, y: f32) -> Option<u64> {
	doc.query_all(".dl-key").ok()?.into_iter().find_map(|key| {
		let hit = doc.rect_now(key).raw().contains(Vec2::new(x, y));
		hit.then(|| doc.attr(key, "data-pane")?.text()?.parse().ok())?
	})
}

/// Takes the finger `ev` is of off its pad.
fn lift(doc: &mut Document, ev: &Event) -> Option<Finger> {
	finger(doc, ev)?;
	let root = doc.root();
	let mut finger = doc.take_state::<Finger>(root)?;
	if let Some(timer) = finger.stays.take() {
		doc.cancel_timer_for(finger.node, timer);
	}
	let shell = shell(doc);
	doc.remove_class(shell, "touched");
	doc.remove_class(shell, "drops");
	Some(finger)
}

fn up(doc: &mut Document, ev: &mut Event) {
	// A finger resting on a key is also a secondary click there.
	if ev.button != PointerButton::Primary {
		return;
	}
	let Some(finger) = lift(doc, ev) else {
		return;
	};
	let act = match finger {
		Finger { talks: false, tap: Some(tap), .. } => tap,
		Finger { locked: true, .. } => return,
		Finger { drops: true, .. } => Act::Cancel,
		_ => Act::Release,
	};
	tell(doc, act);
}

/// The system took the finger away, or it scrolls.
fn canceled(doc: &mut Document, ev: &mut Event) {
	if lift(doc, ev).is_some_and(|finger| finger.talks && !finger.locked) {
		tell(doc, Act::Cancel);
	}
}

/// A click without a finger, from assistive technology or a keyboard: talk
/// is pressed and let go at once, so it listens until the next click.
fn clicked(doc: &mut Document, ev: &Event, whom: Whom) {
	doc.emit(ev.current, Act::Press(whom));
	doc.emit(ev.current, Act::Release);
}

#[cfg(test)]
mod tests {
	use stencil_ui::{InputEvent, Modifiers, Pointer, PointerType};

	use super::*;

	/// The lower screen showing `pad`.
	fn lower(pad: Pad) -> Lower {
		crate::i18n::init();
		let look = Look { zoom: 1.0, ..Look::default() };
		let feed = Rc::new(Feed { look, pad, ..Feed::default() });
		let mut lower = Lower::new(Shared::new(Link { feed, ..Link::default() }));
		lower.ui.set_viewport(SIZE.w, SIZE.h, 1.0);
		lower.wait(0.0);
		// What it shows has come in.
		lower.wait(1000.0);
		lower
	}

	impl Lower {
		/// Finger `id` goes down at `at`, moves there (`None`) or lifts there.
		fn finger(&mut self, id: u32, down: Option<bool>, at: Vec2) {
			let (x, y, mods) = (at.x, at.y, Modifiers::default());
			let button = PointerButton::Primary;
			let pointer = Pointer { kind: PointerType::Touch, id, ..Pointer::MOUSE };
			self.ui.handle_input(match down {
				Some(true) => InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods },
				Some(false) => InputEvent::PointerUp { x, y, button, pointer, mods },
				None => InputEvent::PointerMove { x, y, pointer, mods },
			});
		}

		/// `ms` go by.
		fn wait(&mut self, ms: f64) {
			let now = self.ui.now + ms;
			stencil_window::update(self, now);
		}

		/// What was touched since last asked.
		fn acts(&self) -> Vec<Act> {
			self.link.update(|link| std::mem::take(&mut link.acts))
		}
	}

	#[test]
	fn a_finger_resting_on_the_pad_talks_until_it_lifts() {
		let mut lower = lower(Pad::Talk);
		let at = Vec2::new(SIZE.w / 2.0, SIZE.h / 2.0);
		lower.finger(2, Some(true), at);
		for _ in 0..20 {
			lower.wait(100.0);
		}
		assert_eq!(lower.acts(), [Act::Press(Whom::Here)]);
		// The other thumb is no part of it, nor what is drawn meanwhile.
		lower.finger(3, Some(true), at + Vec2::new(80.0, 0.0));
		lower.finger(3, Some(false), at + Vec2::new(80.0, 0.0));
		lower.link.update(|link| {
			let look = link.feed.look.clone();
			link.feed =
				Rc::new(Feed { look, pad: Pad::Setup(SpeechAccess::Microphone), ..Feed::default() });
		});
		lower.sync();
		lower.wait(16.0);
		assert_eq!(lower.acts(), []);
		lower.finger(2, Some(false), at);
		assert_eq!(lower.acts(), [Act::Release]);
	}

	#[test]
	fn a_drafts_words_scroll_under_a_finger_moving_on_and_are_said_again_under_one_that_stays() {
		let word = |at| Word { text: format!("word{at}"), picked: false, live: false };
		let mut lower = lower(Pad::Draft((0..200).map(word).collect(), Vec::new()));
		let at = |lower: &Lower, word: usize| {
			let node = lower.ui.query_all(".dl-word").unwrap()[word];
			lower.ui.rect_now(node).raw().center()
		};
		let first = at(&lower, 0);
		let from = at(&lower, 30);
		lower.finger(2, Some(true), from);
		for step in 1..=6 {
			lower.wait(16.0);
			lower.finger(2, None, from - Vec2::new(0.0, 10.0 * step as f32));
		}
		lower.wait(500.0);
		assert_eq!(lower.acts(), [], "it scrolls");
		lower.finger(2, Some(false), from - Vec2::new(0.0, 60.0));
		lower.wait(2000.0);
		assert!(at(&lower, 0).y < first.y - 50.0);
		assert_eq!(lower.acts(), []);

		let rests = at(&lower, 36);
		lower.finger(2, Some(true), rests);
		for _ in 0..10 {
			lower.wait(100.0);
		}
		assert_eq!(lower.acts(), [Act::Again(36)]);
		lower.finger(2, Some(false), rests);
		assert_eq!(lower.acts(), [Act::Release]);
	}
}
