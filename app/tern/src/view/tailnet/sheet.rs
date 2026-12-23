//! The Tailscale flow on a touch screen: one surface that draws whatever
//! [`Screen`] the flow is on, and the rows both Hosts pages list for the
//! tailnets signed in to.
//!
//! On the phone shell the surface is a sheet in the phone's own sheet style
//! ([`phone_sheet`]); in a window too wide for the shell (an Android tablet,
//! a Chromebook, a foldable opened up outside the shell) it is the dialog
//! Add a host by address uses ([`crate::view::hosts`]: same material,
//! width, dismissal, Esc and Back). One [`draw`] fills either: the title
//! (the dialog's; the sheet has it in its header), the detail line, then
//! what the screen has: the code (a white card another device's camera
//! reads, shown only in a window wide enough for someone to stand beside
//! it: a phone signs in here, so it has none), a field with the system
//! keyboard (a secret one masked, no autocorrect; Return submits), the rows
//! (list rows 44 px high), the steps of getting in (a mark and a label a
//! row: done, running with its note, next) or a quiet busy ring. A button
//! that leaves for a pairing link ([`Does::Link`]) is not drawn: the page
//! behind offers the scanner and the address. The buttons sit in the
//! sheet's foot, or the dialog's, side by side with the lead one accented
//! and trailing, stacked with the lead on top when there are three.
//!
//! A step that follows another patches the same nodes, so what did not
//! change is not rebuilt and focus stays where it was; a field a step starts
//! afresh is emptied and takes the keyboard. Resizing across the shell's
//! threshold moves an open flow to the other surface at the same step, with
//! what was typed. Android's Back (and Esc) press the screen's Back or Close
//! button; a swipe down, the scrim or the backdrop closes the flow, giving
//! up what was under way. Nothing shows while the window is the two-screen
//! hub's ([`Tern::is_duo`]): the hub draws the same screens on its pads.

use std::sync::Arc;

use stencil_i18n::tr;
use stencil_kit::{Dialog, DialogHandle, FieldAction, FieldHandle, TextField};
use stencil_tailnet::State;
use stencil_ui::{Document, Event, EventKind, Key, NodeId, top_layer::DismissReason, ui};
use tern_icons::Icon;

use super::{At, Button, Does, Kind, Screen};
use crate::{
	tailnet as nodes,
	view::{
		Tern, hosts,
		phone_sheet::{self, Parts, Spec},
		qr::QrPaint,
		touch::{self, Haptic},
	},
};

/// The flow's skin: the screens' parts, and the Tailscale rows of the
/// phone's Hosts page.
pub(in crate::view) const TAILNET: stencil_ui::Sheet =
	stencil_ui::sheet!("../../../styles/tailnet.css");

/// What the open surface holds, kept on its anchor (`#tn-tailnet`) while it
/// shows.
struct Shown {
	/// What it is drawn on.
	surface: Surface,
	/// The surface's root: the sheet or the dialog's layer.
	root:    NodeId,
	/// The page's content (`.tnt`).
	body:    NodeId,
	/// The buttons' bar (`.tnt-foot`).
	bar:     NodeId,
	/// The field's component root; it stays mounted, hidden while a screen
	/// has none.
	field:   NodeId,
	/// The screen drawn now.
	screen:  Screen,
	/// What the field is for.
	asks:    Option<Asks>,
}

/// What a flow is drawn on.
#[derive(Clone, Copy)]
enum Surface {
	/// The phone shell's sheet.
	Sheet,
	/// The dialog a wide window uses.
	Dialog(DialogHandle),
}

/// What a screen's field is for: a step that asks something else starts the
/// field empty.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Asks {
	/// The step.
	kind:   Kind,
	/// The field's label.
	label:  String,
	/// Whether it takes a secret.
	secret: bool,
}

/// Mounts the anchor into `<body>`: the node the open surface's state lives
/// on.
pub fn mount(app: &mut Tern) {
	let ui = &mut app.ui;
	let body = ui.body();
	ui!(retain ui, body => <div id="tn-tailnet" hidden aria-hidden="true"/>);
}

/// The anchor [`mount`] made.
fn anchor(ui: &Document) -> Option<NodeId> {
	ui.get_element_by_id("tn-tailnet")
}

/// Whether the window shows the phone shell's sheet rather than the dialog.
fn on_sheet(app: &Tern) -> bool {
	crate::view::phone::on(app)
}

/// Shows, updates, moves or hides the surface to match the flow's current
/// screen. Flow calls it after every change; the phone shell, as it turns
/// on or off.
pub fn present(app: &mut Tern) {
	let Some(anchor) = anchor(&app.ui) else {
		return;
	};
	let screen = if app.is_duo() {
		None
	} else {
		super::screen(app)
	};
	let on_dialog = app
		.ui
		.state::<Shown>(anchor)
		.map(|shown| matches!(shown.surface, Surface::Dialog(_)));
	match (screen, on_dialog) {
		(None, None) => {},
		(None, Some(_)) => hide(app, anchor),
		(Some(screen), None) => show(app, anchor, screen, None),
		(Some(screen), Some(dialog)) if dialog != on_sheet(app) => update(app, anchor, screen),
		(Some(screen), Some(_)) => {
			let draft = typed(app);
			hide(app, anchor);
			show(app, anchor, screen, draft);
		},
	}
}

/// Opens the surface the window uses on `screen`, with `draft` typed in its
/// field.
fn show(app: &mut Tern, anchor: NodeId, screen: Screen, draft: Option<String>) {
	if on_sheet(app) {
		// A long list of computers opens tall; every other step rests at its
		// page's height.
		let detent = if screen.rows.len() > 6 {
			phone_sheet::Detent::Large
		} else {
			phone_sheet::Detent::Medium
		};
		let spec = Spec::new(screen.title.clone())
			.at(detent)
			.skins(&[TAILNET])
			.on_close(move |app: &mut Tern| closed(app, anchor));
		phone_sheet::open(app, spec, move |app, parts| {
			sheet(app, anchor, parts, screen, draft);
		});
	} else {
		dialog(app, anchor, screen, draft);
	}
}

/// Closes the surface for a flow that is over or moving; the flow needs no
/// word of it.
fn hide(app: &mut Tern, anchor: NodeId) {
	let Some(shown) = app.ui.take_state::<Shown>(anchor) else {
		return;
	};
	match shown.surface {
		Surface::Sheet => phone_sheet::close(app),
		Surface::Dialog(handle) => handle.close(&mut app.ui),
	}
}

/// The surface went away on its own (a swipe down, the scrim, the backdrop,
/// another sheet): the flow gives up what it was doing.
fn closed(app: &mut Tern, anchor: NodeId) {
	if app.ui.take_state::<Shown>(anchor).is_some() && super::is_open(app) {
		super::close(app);
	}
}

/// Fills the sheet's parts as it opens and takes the keys it owns.
fn sheet(app: &mut Tern, anchor: NodeId, parts: Parts, screen: Screen, draft: Option<String>) {
	let ui = &mut app.ui;
	// Every screen has its own buttons: the header's Done would repeat them.
	ui.set_attr(parts.done, "hidden", true);
	ui.on_layer_dismiss_with_reason(parts.root, |doc, reason| {
		crate::view::defer(doc, move |app| match reason {
			DismissReason::Request => back(app),
			DismissReason::Light => {
				phone_sheet::escape(app);
			},
		});
	});
	ui.on_capture(parts.root, EventKind::KeyDown, |doc, ev| {
		if ev.key == Some(Key::Escape) && !(ev.mods.primary || ev.mods.secondary || ev.mods.alt) {
			ev.prevent();
			ev.stop();
			crate::view::defer(doc, back);
		}
	});
	let body = ui!(retain ui, parts.page => <div class="tnt"/>);
	let bar = ui!(retain ui, parts.foot => <div class="tnt-foot"/>);
	fill(ui, anchor, Surface::Sheet, parts.root, (body, bar), screen, draft);
}

/// Opens the dialog Add a host by address uses on `screen`.
fn dialog(app: &mut Tern, anchor: NodeId, screen: Screen, draft: Option<String>) {
	let scope = app.ui.body();
	let handle = Dialog::new(screen.title.clone())
		.no_cancel()
		.dismiss_on_backdrop()
		.on_close(move |doc| crate::view::defer(doc, move |app| closed(app, anchor)))
		.on_escape(|doc| {
			crate::view::defer(doc, back);
			true
		})
		.open(&mut app.ui, scope);
	let ui = &mut app.ui;
	ui.set_attr(handle.layer, "id", "tn-tailnet-dialog");
	ui.add_class(handle.layer, "tn-host-layer");
	ui.add_class(handle.layer, "tnt-layer");
	ui.add_class(handle.card, "tn-host-dialog");
	ui.attach_component_sheets(handle.layer, stencil_kit::DIALOG_HOST, &[hosts::HOSTS, TAILNET]);
	let body = ui!(retain ui, handle.body => <div class="tnt"/>);
	let bar = ui!(retain ui, handle.body => <div class="tnt-foot"/>);
	fill(ui, anchor, Surface::Dialog(handle), handle.layer, (body, bar), screen, draft);
}

/// Draws `screen` into a surface just opened, takes the focus and keeps the
/// state.
fn fill(
	ui: &mut Document,
	anchor: NodeId,
	surface: Surface,
	root: NodeId,
	(body, bar): (NodeId, NodeId),
	screen: Screen,
	draft: Option<String>,
) {
	let field = draw(ui, body, bar, &screen);
	let asks = asks(&screen);
	if asks.is_some() {
		if let (Some(text), Some(input)) = (draft, handle(ui, field)) {
			input.set_value(ui, &text);
		}
		focus_field(ui, body, field);
	}
	ui.set_state(anchor, Shown { surface, root, body, bar, field, screen, asks });
}

/// Moves the surface to `screen`, patching what differs.
fn update(app: &mut Tern, anchor: NodeId, screen: Screen) {
	let Some(mut shown) = app.ui.take_state::<Shown>(anchor) else {
		return;
	};
	if shown.screen != screen {
		if shown.screen.title != screen.title {
			match shown.surface {
				Surface::Sheet => phone_sheet::retitle(app, screen.title.clone(), None),
				Surface::Dialog(handle) => handle.set_title(&mut app.ui, &screen.title),
			}
		}
		if screen.bad && !shown.screen.bad {
			touch::haptic(app, Haptic::Error);
		}
		let ui = &mut app.ui;
		shown.field = draw(ui, shown.body, shown.bar, &screen);
		let asks = asks(&screen);
		let fresh = asks.is_some() && (asks != shown.asks || (screen.bad && !shown.screen.bad));
		let focus = ui.focused();
		let inside = |ui: &Document, node: NodeId| {
			focus.is_some_and(|f| f == node || ui.ancestors(f).any(|a| a == node))
		};
		if fresh {
			if let Some(input) = handle(ui, shown.field) {
				input.set_value(ui, "");
			}
			focus_field(ui, shown.body, shown.field);
		} else if (asks.is_none() && inside(ui, shown.field)) || !inside(ui, shown.root) {
			// Back to the surface itself, never onto a button: no ring.
			match shown.surface {
				Surface::Sheet => ui.focus(shown.root),
				Surface::Dialog(handle) => handle.focus_first(ui),
			}
		}
		shown.screen = screen;
		shown.asks = asks;
	}
	app.ui.set_state(anchor, shown);
}

/// What `screen`'s field asks, if it has one.
fn asks(screen: &Screen) -> Option<Asks> {
	screen.field.as_ref().map(|f| Asks {
		kind:   screen.kind,
		label:  f.label.clone(),
		secret: f.secret,
	})
}

/// The mounted field's handle.
fn handle(ui: &Document, field: NodeId) -> Option<FieldHandle> {
	ui.component_state::<TextField>(field).map(|s| s.field())
}

/// Gives the field the keyboard once it has its place.
fn focus_field(ui: &mut Document, body: NodeId, field: NodeId) {
	if let Some(input) = handle(ui, field).map(|h| h.input) {
		ui.after_layout(body, move |doc| {
			doc.focus(input);
			doc.raise_keyboard();
		});
	}
}

/// Patches the page and the buttons' bar to `screen`; returns the field's
/// component root.
fn draw(ui: &mut Document, body: NodeId, bar: NodeId, screen: &Screen) -> NodeId {
	let mut field = NodeId::default();
	let mut qr = NodeId::default();
	let label = screen.field.as_ref().map_or("", |f| f.label.as_str());
	let calm = screen.rows.is_empty() && screen.field.is_none();
	// The pairing link has no use here: the page behind offers the scanner
	// and the address.
	let buttons: Vec<&Button> = screen
		.buttons
		.iter()
		.filter(|b| b.does != Does::Link)
		.collect();
	ui!(patch ui, body =>
		<div class="tnt" class:calm={calm} data-kind={kind_name(screen.kind)}
			aria-busy={if screen.busy { "true" } else { "false" }}>
			<h2 class="tnt-title">{&screen.title}</h2>
			if let Some(icon) = glyph(screen) {
				<span class="tnt-glyph" aria-hidden="true"><i:{icon}/></span>
			}
			<p class="tnt-detail" class:bad={screen.bad} role={if screen.bad { "alert" } else { "status" }}
				hidden={screen.detail.is_empty()}>{&screen.detail}</p>
			<div class="tnt-code" hidden={screen.code.is_none()}>
				<div ref={&mut qr} class="tnt-qr" role="img" aria-label={screen.title.as_str()}/>
			</div>
			<div class="tnt-ask" hidden={screen.field.is_none()}>
				<div class="tnt-field">
					<TextField ref={&mut field} label={label} placeholder={label}
						on:action={|doc, _, act| {
							let FieldAction::Submit(text) = act else {
								return false;
							};
							let text = text.clone();
							crate::view::defer(doc, move |app| super::press(app, Does::Submit, Some(text)));
							true
						}}/>
				</div>
			</div>
			<div class="tnt-rows" role="list" aria-label={screen.title.as_str()}
				hidden={screen.rows.is_empty()}>
				for (i, row) in screen.rows.iter().enumerate(), key = i {
					<button class="tnt-row" class:dim={row.dim} type="button" role="listitem"
						on:click={tap_row(i)}>
						<i:{row.icon} aria-hidden="true"/>
						<span class="tnt-lbl">{&row.label}</span>
						<span class="tnt-val" hidden={row.detail.is_empty()}>{&row.detail}</span>
					</button>
				}
			</div>
			<ol class="tnt-steps" aria-label={screen.title.as_str()} hidden={screen.steps.is_empty()}>
				for (i, stage) in screen.steps.iter().enumerate(), key = i {
					<li class={match stage.at { At::Done => "tnt-stp done", At::Now => "tnt-stp act", At::Next => "tnt-stp pend" }}
						aria-current={if stage.at == At::Now { "step" } else { "false" }}>
						<span class="mk" aria-hidden="true"><i:check/></span>
						<div class="tx">
							<span class="lb">{&stage.label}</span>
							<span class="nt" hidden={stage.note.is_empty()}>{&stage.note}</span>
						</div>
					</li>
				}
			</ol>
			<div class="tnt-busy" role="progressbar" aria-label={screen.title.as_str()}
				hidden={!screen.busy || !screen.steps.is_empty()}><span class="tnt-spin" aria-hidden="true"/></div>
		</div>
	);
	ui!(patch ui, bar =>
		<div class="tnt-foot" class:stack={buttons.len() > 2} role="group">
			for b in buttons.iter().copied(), key = b.does as u8 {
				<button class="tnt-btn tp-press" class:lead={b.lead} type="button" on:click={tap(b.does)}>
					if let Some(icon) = b.icon { <i:{icon} aria-hidden="true"/> }
					<span>{&b.label}</span>
				</button>
			}
		</div>
	);
	if let Some(code) = &screen.code
		&& ui
			.painted::<QrPaint>(qr)
			.is_none_or(|paint| !Arc::ptr_eq(&paint.0, code))
	{
		ui.set_painted(qr, QrPaint(Arc::clone(code)));
	}
	if let (Some(f), Some(input)) = (&screen.field, handle(ui, field).map(|h| h.input)) {
		ui.set_attr(input, "type", if f.secret { "password" } else { "text" });
		ui.set_attr(input, "spellcheck", "false");
		ui.set_attr(input, "autocapitalize", "off");
	}
	field
}

/// The bare glyph over a screen that has only a line to say.
const fn glyph(screen: &Screen) -> Option<Icon> {
	match screen.kind {
		Kind::Approval => Some(Icon::Clock),
		Kind::Machines if screen.rows.is_empty() => Some(Icon::Laptop),
		Kind::Failed => Some(Icon::Warn),
		_ => None,
	}
}

/// A step's name for the page's `data-kind`.
const fn kind_name(kind: Kind) -> &'static str {
	match kind {
		Kind::SignIn => "sign-in",
		Kind::Approval => "approval",
		Kind::Machines => "machines",
		Kind::Account => "account",
		Kind::Password => "password",
		Kind::Confirm => "confirm",
		Kind::Joining => "joining",
		Kind::Failed => "failed",
	}
}

/// What a press on a button does.
fn tap(does: Does) -> impl Fn(&mut Document, &mut Event) + Clone + 'static {
	move |doc, _| crate::view::defer(doc, move |app| button(app, does))
}

/// What a press on row `i` does.
fn tap_row(i: usize) -> impl Fn(&mut Document, &mut Event) + Clone + 'static {
	move |doc, _| {
		crate::view::defer(doc, move |app| {
			touch::haptic(app, Haptic::Selection);
			super::pick(app, i);
		});
	}
}

/// A button pressed.
fn button(app: &mut Tern, does: Does) {
	touch::haptic(app, Haptic::Light);
	let text = typed(app);
	super::press(app, does, text);
}

/// What the field holds, while the screen has one.
fn typed(app: &Tern) -> Option<String> {
	let anchor = anchor(&app.ui)?;
	let shown = app.ui.state::<Shown>(anchor)?;
	shown.screen.field.as_ref()?;
	Some(handle(&app.ui, shown.field)?.value(&app.ui))
}

/// Android's Back and Esc: the screen's Back button, else its Close, else
/// the surface's own way out.
fn back(app: &mut Tern) {
	let does = super::screen(app).and_then(|screen| {
		let has = |wanted: Does| screen.buttons.iter().any(|b| b.does == wanted);
		if has(Does::Back) {
			Some(Does::Back)
		} else if has(Does::Close) {
			Some(Does::Close)
		} else {
			None
		}
	});
	match does {
		Some(does) => {
			let text = typed(app);
			super::press(app, does, text);
		},
		None => super::close(app),
	}
}

// ------------------------------------------------------------ the rows

/// A tailnet signed in to, as the Hosts pages list it: Settings and the
/// phone's page say the same words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::view) struct Listed {
	/// Its account's number.
	pub id:    u32,
	/// The first line: whose it is, else its name.
	pub title: String,
	/// The second line: its name and what it needs or how many computers it
	/// lists.
	pub line:  String,
	/// What its dot shows (`live`, `busy` or `wait`: `.tn-hdot`).
	pub dot:   &'static str,
	/// Where its node stands.
	pub state: State,
}

/// The tailnets to list: the ones that run, wait for an admin's approval or
/// are starting or signing in again, each under its name. An account still
/// in its first sign-in is not listed: its sheet is.
pub(in crate::view) fn listed() -> Vec<Listed> {
	let accounts = nodes::accounts();
	let machines = nodes::machines(&accounts);
	accounts
		.iter()
		.filter_map(|account| {
			let status = &*account.status;
			let named = !(status.login.is_empty() && status.tailnet.is_empty());
			if !named && status.state != State::Approval {
				return None;
			}
			let (title, mut parts) = if status.login.is_empty() {
				(status.tailnet.clone(), Vec::new())
			} else {
				let tailnet = Some(status.tailnet.clone()).filter(|t| !t.is_empty());
				(status.login.clone(), tailnet.into_iter().collect())
			};
			let (words, dot) = match status.state {
				State::Running => {
					let computers = machines.iter().filter(|m| m.account == account.id).count();
					(tr!("tailnet.computers", count = computers), "live")
				},
				State::Approval => (tr!("tailnet.row.approval").to_string(), "wait"),
				State::SignIn => (tr!("tailnet.row.renew").to_string(), "wait"),
				State::Starting => (tr!("tailnet.row.connecting").to_string(), "busy"),
			};
			parts.push(words);
			Some(Listed { id: account.id, title, line: parts.join(" · "), dot, state: status.state })
		})
		.collect()
}

/// The tailnets the Hosts pages list, `None` where the build has no Tailscale
/// library (no section, no rows).
pub(in crate::view) fn offered() -> Option<Vec<Listed>> {
	nodes::available().then(listed)
}

/// Signs out of tailnet `id` without asking (signing in again is one tap)
/// and says so.
pub(in crate::view) fn sign_out(app: &mut Tern, id: u32) {
	let name = nodes::accounts().into_iter().find(|a| a.id == id).map(|a| {
		if a.status.tailnet.is_empty() {
			a.status.login.clone()
		} else {
			a.status.tailnet.clone()
		}
	});
	nodes::sign_out(id);
	if let Some(name) = name {
		stencil_kit::toast(&mut app.ui, &tr!("tailnet.signed_out", tailnet = &name), "");
	}
	app.render();
}
