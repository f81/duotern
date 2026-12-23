//! The upper screen's own views, over the agent's chat (`.du`): who it is,
//! the wall of every agent, the new agent's folder, a step of the Tailscale
//! flow, and what is being said.
//!
//! The flow's step shows what the lower screen decides on: the code to scan,
//! the field that is typed in (Return submits it), the computer under the
//! cursor, or just its title.
//!
//! What is said rises from the hinge as an outgoing message while it is
//! heard. Sent, it goes up into the chat; taken back, it sinks to the lower
//! screen, where its words can be fixed.

use std::sync::Arc;

use stencil_i18n::tr;
use stencil_ui::{Document, Event, Key, NodeId, Sheet, sheet, ui};
use tern_icons::Icon;

use super::{
	super::{
		Tern,
		deck::{self, Deck},
		park::digest::{Digest, Reach, Step, Went},
		qr::QrPaint,
		standing::Group,
		tailnet::{Does, Kind, called, os_label},
	},
	Scene,
	feed::{Ask, Chip, Feed, Gone, Pad, Said, Stage, Tail},
	wave::Hinge,
};

const UPPER: Sheet = sheet!("../../../styles/duo.css", effects);

/// How many columns `count` agents stand in, on the wall and on the keys
/// under it alike, so each key lies where its agent does.
pub fn columns(count: usize) -> usize {
	match count {
		0..=3 => count.max(1),
		4 => 2,
		5 | 6 => 3,
		_ => 4,
	}
}

/// Mounts `.du` over the panes: empty until both screens are used.
pub fn mount(app: &mut Tern) -> NodeId {
	let panel = app.regions.panel;
	let ui = &mut app.ui;
	stencil_kit::add_sheets(ui, &[UPPER]);
	ui!(retain ui, panel => <div class="du"/>)
}

/// The microphone hears `level`.
pub fn level(app: &mut Tern, level: f32) {
	let now = app.ui.now;
	if let Some(&wave) = app.ui.children(app.duo.top).last() {
		app.ui
			.update_painted::<Hinge, _>(wave, |wave| wave.hear(level, now));
	}
}

/// Draws `feed` over the agent's chat; the default one, nothing.
pub fn render(app: &mut Tern, feed: &Feed) {
	let on = app.is_duo();
	let Tern { ui, duo, .. } = app;
	let top = duo.top;
	// What a question is answered with is the lower screen's to show.
	let root = ui.root();
	let ask = match &feed.pad {
		Pad::Ask(ask) => Some(ask),
		_ => None,
	};
	ui.toggle_class(root, "tn-duo-asks", ask.is_some_and(Ask::answerable));
	ui.toggle_class(root, "tn-duo-sheet", ask.is_some_and(|ask| ask.sheet));
	ui.toggle_class(root, "tn-duo-away", feed.away.is_some());
	if !on {
		for child in ui.children(top).to_vec() {
			ui.remove(child);
		}
		return;
	}
	let said = &feed.said;
	let was = ui.state::<Shown>(top).copied().unwrap_or_default();
	ui.set_state(top, Shown(said.stage));
	ui.patch_attr(top, "data-scene", feed.scene.key());
	ui.patch_attr(top, "data-stage", said.stage.key());
	let chip = feed.chosen.map(|at| &feed.chips[at]);
	// Pairing a computer has the whole screen, and what is open over the
	// agent is not to be covered.
	let connects = feed.connects;
	let tail = match &feed.pad {
		Pad::Tailnet(tail) => Some(tail),
		_ => None,
	};
	let bare = connects || feed.pad == Pad::Above || tail.is_some();
	let wall = feed.scene.overall() && !bare;
	let new = feed.scene == Scene::New && !bare;
	let files = match &feed.pad {
		Pad::Changes(map) if !map.files.is_empty() => Some(&map.files),
		_ => None,
	};
	let mut wave = None;
	ui!(patch ui, top =>
		<div>
			if let Some(chip) = chip.filter(|_| !bare && !wall && !new) {
				<header class="du-head">
					<span class="du-ic" aria-hidden="true">{deck::IconStack(&tile(chip))}</span>
					<span class="du-n">{&chip.name}</span>
					<span class="du-t">{&chip.title}</span>
					if let Some(files) = files {
						<span class="du-st">{tr!("duo.top.files", count = files.len())}</span>
						<span class="du-add">{format!("+{}", files.iter().map(|file| file.added).sum::<u64>())}</span>
						<span class="du-del">{format!("−{}", files.iter().map(|file| file.removed).sum::<u64>())}</span>
					} else {
						<span class="du-st" data-group={chip.group.key()}>{chip.standing()}</span>
						<span class="du-at">{&chip.at}</span>
					}
				</header>
			}
			if wall {
				{|doc, parent| tiles(doc, parent, feed, &duo.tiles)}
			}
			if new {
				<div class="du-new">
					<i:sparkle/>
					<span class="du-new-l">{tr!("duo.top.new_agent")}</span>
					<span class="du-new-f">{&feed.folder}</span>
				</div>
			}
			if let Some(tail) = tail {
				{|doc, parent| step(doc, parent, tail)}
			}
			if let Some(away) = feed.away.as_ref().filter(|_| !bare) {
				<div class="du-away" class:bad={away.gone == Gone::Failed} role="status">
					<span class="du-away-m" aria-hidden="true"/>
					<span class="du-away-t">{if away.gone == Gone::Failed {
						tr!("phone.shell.cannot_reach", name = away.name.as_str())
					} else {
						tr!("stage.link.reconnecting_to", w_name = away.name.as_str())
					}}</span>
				</div>
			}
			{|doc, parent| bubble(doc, parent, said, was.0)}
			<div ref={&mut wave} class="du-wave" aria-hidden="true"/>
		</div>
	);
	let wave = wave.expect("the waveform is always there");
	if ui.painted::<Hinge>(wave).is_none() {
		ui.set_painted(wave, Hinge::new(false));
	}
	if said.stage.listens() != was.0.listens() {
		ui.update_painted::<Hinge, _>(wave, |wave| wave.open(said.stage.listens()));
	}
}

/// The stage of the message last drawn (`.du`'s state).
#[derive(Clone, Copy, Default)]
struct Shown(Stage);

/// The step whose field is in view, so another step starts a field of its
/// own, empty and focused (`.du`'s state).
struct Typing(String);

/// What the text a step asks for holds: the upper screen's field, when it
/// has one.
pub fn typed(app: &Tern) -> Option<String> {
	let doc = &app.ui;
	let field = doc.query_all_in(app.duo.top, ".du-tn-in").ok()?;
	Some(doc.input_value(*field.first()?).to_owned())
}

/// Submits the field, on Return.
fn entered(doc: &mut Document, ev: &mut Event) {
	if ev.key == Some(Key::Enter) {
		ev.prevent();
		super::super::defer(doc, |app| super::flow(app, Does::Submit));
	}
}

/// A computer as the tailnet knows it: its system and address.
fn facts(node: &stencil_net::tailscale::Node) -> String {
	let os = os_label(&node.os);
	match node.ip {
		Some(ip) => format!("{os} · {ip}"),
		None => os,
	}
}

/// What a step says large and under it, and whether the computer it is
/// about is on (`None`: that is not said).
fn words(tail: &Tail) -> (String, String, Option<bool>) {
	let screen = &tail.screen;
	let row = screen.rows.get(tail.at);
	match (screen.kind, row, &tail.joining) {
		// The one the pad stands on; with no cursor (a touch only), the
		// tailnet and how many computers it has.
		(Kind::Machines, Some(row), _) if tail.pointed => match &tail.machine {
			Some(machine) => (
				called(&row.label, tail.who.as_deref()),
				facts(&machine.node),
				Some(machine.node.online),
			),
			None => (row.label.clone(), row.detail.clone(), Some(!row.dim)),
		},
		(Kind::Machines, Some(_), _) => {
			let name = if tail.tailnet.is_empty() {
				screen.title.clone()
			} else {
				tail.tailnet.clone()
			};
			(name, tr!("tailnet.computers", count = screen.rows.len()), None)
		},
		// The computer being logged in to.
		(Kind::Account, _, Some(node)) if screen.field.is_none() => {
			(called(&node.name, tail.joined.as_deref()), facts(node), None)
		},
		(Kind::SignIn, ..) if screen.code.is_some() => {
			(screen.title.clone(), tr!("duo.tailnet.scan").into_owned(), None)
		},
		(Kind::Confirm, _, joining) => {
			let name = joining
				.as_ref()
				.map_or_default(|node| called(&node.name, tail.joined.as_deref()));
			let detail = format!(
				"{} {}",
				tr!("duo.tailnet.scan_confirm", name = name.as_str()),
				tr!("tailnet.confirm.check", name = name.as_str())
			);
			(screen.title.clone(), detail, None)
		},
		_ => (screen.title.clone(), screen.detail.clone(), None),
	}
}

/// A step of the Tailscale flow, over everything: the code to scan beside
/// its words, else its title, large, with a field when it asks for typing,
/// the computer under the cursor, or the steps of getting in.
fn step(doc: &mut Document, parent: NodeId, tail: &Tail) -> NodeId {
	let screen = &tail.screen;
	let code = screen.code.as_ref();
	let field = screen.field.as_ref();
	let (title, detail, on) = words(tail);
	let secret = field.is_some_and(|field| field.secret);
	let icon = tail.mark();
	let root = ui!(retain doc, parent =>
		<div class="du-tn" class:code={code.is_some()} class:busy={screen.busy} class:fail={screen.bad}>
			if code.is_some() {
				<div class="du-tn-card">
					<div class="du-tn-qr" role="img" aria-label={&screen.title}/>
				</div>
			} else {
				<i:{icon}/>
			}
			<div class="du-tn-x">
				<span class="du-tn-t">{title}</span>
				if !detail.is_empty() {
					<span class="du-tn-d">{detail}</span>
				}
				if let Some(online) = on {
					<span class="du-tn-s" class:on={online}><i/>{if online { tr!("duo.tailnet.online") } else { tr!("duo.tailnet.offline") }}</span>
				}
				if !screen.steps.is_empty() {
					<ol class="du-tn-steps">
						for (at, stage) in screen.steps.iter().enumerate(), key = at {
							<li class="du-tn-step" data-at={stage.at.key()}>
								<span class="du-tn-mark" aria-hidden="true"><i:check/></span>
								<span class="du-tn-step-x">
									<span class="du-tn-step-l">{&stage.label}</span>
									if !stage.note.is_empty() {
										<span class="du-tn-step-n">{&stage.note}</span>
									}
								</span>
							</li>
						}
					</ol>
				}
				if let Some(field) = field {
					if secret {
						<input class="du-tn-in" type="password" placeholder={&field.label} aria-label={&field.label}
							autocomplete="off" spellcheck="false" on:keydown={|doc, ev| entered(doc, ev)}/>
					} else {
						<input class="du-tn-in" type="text" placeholder={&field.label} aria-label={&field.label}
							autocomplete="off" spellcheck="false" on:keydown={|doc, ev| entered(doc, ev)}/>
					}
				}
			</div>
		</div>
	);
	let qr = doc
		.query_all_in(root, ".du-tn-qr")
		.ok()
		.and_then(|found| found.first().copied());
	if let (Some(code), Some(qr)) = (code, qr)
		&& doc
			.painted::<QrPaint>(qr)
			.is_none_or(|paint| !Arc::ptr_eq(&paint.0, code))
	{
		doc.set_painted(qr, QrPaint(Arc::clone(code)));
	}
	// What a step asks to be typed starts empty, and is where typing goes.
	let input = doc
		.query_all_in(root, ".du-tn-in")
		.ok()
		.and_then(|found| found.first().copied());
	if let Some(input) = input {
		let key = format!("{:?}|{}|{}", screen.kind, screen.title, screen.detail);
		if doc
			.state::<Typing>(parent)
			.is_none_or(|typing| typing.0 != key)
		{
			doc.set_input_value(input, "");
			doc.focus(input);
			// What was pressed is on the other screen, or on the controller.
			doc.raise_keyboard();
			doc.set_state(parent, Typing(key));
		}
	} else {
		doc.take_state::<Typing>(parent);
	}
	root
}

fn tile(chip: &Chip) -> Deck {
	Deck { cards: vec![chip.card], ..Deck::default() }
}

/// Every agent, each where its key lies on the lower screen.
fn tiles(doc: &mut Document, parent: NodeId, feed: &Feed, tiles: &[Digest]) -> NodeId {
	let agents = feed
		.chips
		.iter()
		.zip(tiles)
		.enumerate()
		.filter_map(|(at, (chip, digest))| Some((at, chip.pane?, chip, digest)));
	let count = feed.chips.iter().filter(|chip| chip.pane.is_some()).count();
	let columns = columns(count);
	ui!(retain doc, parent =>
		<div class="du-wall" class:row={count <= columns} class:lone={count == 1}
			style:--du-cols={columns} role="list">
			for (at, pane, chip, digest) in agents, key = pane {
				<div class="du-tile" role="listitem" data-group={chip.group.key()} class:hears={chip.hears}
					class:cur={feed.letters && feed.cursor.or(feed.chosen) == Some(at)}>
					<div class="du-tile-h">
						<span class="du-tile-ic" aria-hidden="true">{deck::IconStack(&tile(chip))}</span>
						<span class="du-tile-n">{&chip.name}</span>
						<span class="du-tile-at">{&chip.at}</span>
					</div>
					<div class="du-tile-t">{&chip.title}</div>
					<div class="du-tile-w">
						<span class="du-tile-d">{&chip.head}</span>
						<span class="du-tile-l">{&chip.line}</span>
					</div>
					if !digest.plan.steps.is_empty() {
						<div class="du-plan" aria-hidden="true">
							for (i, step) in digest.plan.steps.iter().enumerate(), key = i {
								<i class={match step { Step::Done => "d", Step::Now => "n", Step::Todo => "t" }}/>
							}
						</div>
					} else if !digest.trail.is_empty() {
						<div class="du-trail" aria-hidden="true">
							for (i, tick) in digest.trail.iter().enumerate(), key = i {
								<i class={match tick.reach { Reach::Read => "r", Reach::Run => "x", Reach::Edit => "e" }}
									class:bad={tick.went == Went::Wrong}
									class:now={tick.went == Went::Running && chip.group == Group::Working}/>
							}
						</div>
					}
				</div>
			}
		</div>
	)
}

/// The message being said, `was` how far it was when last drawn. It keeps
/// its words as it goes.
fn bubble(doc: &mut Document, parent: NodeId, said: &Said, was: Stage) -> NodeId {
	let up = !matches!(said.stage, Stage::Idle | Stage::Draft);
	let mut words = NodeId::default();
	let root = ui!(retain doc, parent =>
		<div class="du-said" class:up={up} aria-live="polite">
			<div ref={&mut words} class="du-bubble"/>
		</div>
	);
	if up {
		doc.remove_attr(root, "data-went");
		let [before, live, after] = &said.reads;
		let waits = said.stage.listens() && said.reads.iter().all(String::is_empty);
		ui!(patch doc, words =>
			<div>
				<div class="du-to">
					<span>{tr!("duo.top.to", to = said.to.as_str())}</span>
					<span class="du-about">{&said.about}</span>
				</div>
				<div class="du-words" class:waits={waits}>
					if waits {
						<span class="du-dots"><i/><i/><i/></span>
					}
					<span>{before}</span>
					" "
					<span class="live">{live}</span>
					" "
					<span>{after}</span>
				</div>
				if !said.means.is_empty() {
					<div class="du-means"><i:arrow-right/>{&said.means}</div>
				}
			</div>
		);
	} else if was != said.stage {
		let went = match (was, said.stage) {
			(_, Stage::Draft) => "down",
			(Stage::Leaving | Stage::Draft, _) => "sent",
			_ => "gone",
		};
		doc.set_attr(root, "data-went", went);
	}
	root
}
