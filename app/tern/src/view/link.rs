//! A lost connection on the phone shell ([`super::phone`]): what the pane in
//! sight says while its host's link is down, and the screen a relaunch
//! shows while the host it showed last comes back.
//!
//! While the focused pane's remote host is stalled or reconnecting:
//! - **The pane dims** (`#panel.lk-lost`) and keeps what it showed; the top bar
//!   and Back still work.
//! - **The title's second line says so** (`.ph-link` in the top bar's line
//!   under the title): "reconnecting · 4s", counting up, over a warn hairline
//!   under the bar that fills while it connects.
//! - **A pill under the top bar** (`.lk-pill`) names the host and the try, and
//!   offers Retry, which goes busy in place.
//! - **Typing is held and counted** ([`crate::session::Session::held_keys`]): a
//!   chip over the key row says how many keys wait for the host; they go once
//!   it is back, and a press on the chip offers to Drop them.
//!
//! Once the host failed, or [`FAIL_MS`] passed without it, a **failure
//! banner** borrows the top bar in the pill's place and stays (an error
//! haptic once): the host, the tool's own reason, Details (the host's page)
//! and Retry. A swipe up hides it; the title's line, now red ("devbox ·
//! offline"), stays its twin. When the link is back everything goes: the
//! held keys type out, and a retry that brought it back plays a success
//! haptic.
//!
//! **Reconnecting at launch** ([`mount_cold`], [`cold_host`]): the phone's
//! welcome, while the host it showed last is on its way back (or failed to
//! come back), shows that host instead of how to connect a computer: its
//! mark in a ring, what Tern is doing, the host's address, state and who
//! you are there, then Switch host… and Retry now, on a phone in the thumb
//! zone and on two screens on the lower one ([`super::duo`]).

use stencil_i18n::tr;
use stencil_ui::{
	Document, Event, NodeId, PointerButton, TimerId,
	css::{Property as P, Transform},
	ui,
};
use tern_icons::Icon;

use super::{
	Tern,
	commands::Command,
	hosts, menus, phone,
	reactive::{self, Change, Phase, Reaction},
	touch::{self, Haptic},
};
use crate::session::{
	Session,
	hosts::{Host, HostId, HostState},
};

/// How long a link may stay lost before it reads as failed (ms).
pub const FAIL_MS: f64 = 30_000.0;
/// How often the elapsed time ticks while a link is lost (ms).
const TICK_MS: f64 = 1_000.0;
/// How long Retry stays busy at least, and at most without news (ms).
const BUSY_MS: (f64, f64) = (400.0, 2_400.0);
/// How far up a press drags the failure banner before it hides (px).
const HIDE: f32 = 28.0;

/// The phone's word on a lost connection (a field of the app).
#[derive(Debug, Default)]
pub struct Link {
	/// The host whose link is lost in sight, and when (document ms) it was
	/// first seen lost.
	since:   Option<(HostId, f64)>,
	/// The tick while a link is lost.
	tick:    Option<TimerId>,
	/// Retry was pressed (document ms) and the link is not back yet.
	retried: Option<f64>,
	/// The failure banner was swiped away for this failure.
	hid:     bool,
}

#[derive(Clone, Copy)]
enum LinkAction {
	Tick,
	Sync,
	Retry,
	Details,
	Keys(NodeId),
	Hide,
}

pub(in crate::view) fn install(app: &mut Tern) {
	let win = window(app);
	app.ui.on_action(win, move |doc, action: &LinkAction| {
		let action = *action;
		super::defer(doc, move |app| match action {
			LinkAction::Retry => retry(app),
			LinkAction::Details => details(app),
			LinkAction::Keys(anchor) => keys_menu(app, anchor),
			LinkAction::Hide => {
				app.phone_ui.link.hid = true;
				present(app, win);
			},
			LinkAction::Tick => {
				app.phone_ui.link.tick = None;
				present(app, win);
			},
			LinkAction::Sync => present(app, win),
		});
		true
	});
	reactive::install::<Link>(&mut app.ui, win, ());
}

impl Reaction for Link {
	type Props = ();

	const PHASE: Phase = Phase::Effects;

	fn react(app: &mut Tern, owner: NodeId, _: &(), _: Change) {
		if let Some(host) = cold_host(&app.session)
			&& let Some(title) = app.ui.get_element_by_id("tn-hello-w")
			&& let Some(root) = app.ui.parent(title)
		{
			cold_card(&mut app.ui, root, Some(host));
		}
		present(app, owner);
	}
}

fn window(app: &Tern) -> NodeId {
	app.ui
		.get_element_by_id("tn-ph-win")
		.expect("phone window mounted")
}

/// The controls slide with the window card when the drawer opens.
pub fn mount(app: &mut Tern) {
	let win = window(app);
	let top = phone::top_bar(app);
	let ui = &mut app.ui;
	ui!(retain ui, top => <span class="lk-fill" aria-hidden="true"/>);
	controls(app, win, None);
}

/// The host of the pane in sight on the phone, when its link is lost: the
/// host and the pane.
fn lost(app: &Tern) -> Option<(&Host, u64)> {
	if !phone::on(app) {
		return None;
	}
	let s = &app.session;
	let pane = s.focus_id()?;
	let host = s.remote_host_of(pane)?;
	host.link.state.retryable().then_some((host, pane))
}

/// Revisit the live connection on changes and while the elapsed clock runs.
fn present(app: &mut Tern, win: NodeId) {
	let now = app.ui.now;
	let Some((host, pane)) = lost(app).map(|(h, pane)| (h.id, pane)) else {
		if app.phone_ui.link.since.take().is_none() {
			return;
		}
		if app.phone_ui.link.retried.take().is_some() && phone::on(app) {
			touch::haptic(app, Haptic::Success);
		}
		app.phone_ui.link.hid = false;
		if let Some(t) = app.phone_ui.link.tick.take() {
			app.ui.cancel_timer_for(win, t);
		}
		controls(app, win, None);
		return;
	};
	let since = match app.phone_ui.link.since {
		Some((h, at)) if h == host => at,
		_ => {
			app.phone_ui.link.since = Some((host, now));
			app.phone_ui.link.hid = false;
			now
		},
	};
	if app.phone_ui.link.tick.is_none() {
		app.phone_ui.link.tick = Some(app.ui.after_for(win, TICK_MS, move |doc| {
			doc.emit(win, LinkAction::Tick);
		}));
	}
	controls(app, win, Some((host, pane, (now - since).max(0.0))));
}

fn failure(state: &HostState, ms: f64) -> Option<String> {
	match state {
		HostState::Failed(error) => Some(error.clone()),
		HostState::Reconnecting { error, .. } if ms >= FAIL_MS => Some(error.clone()),
		_ if ms >= FAIL_MS => Some(tr!("stage.link.no_answer_for", elapsed_lost_ms = elapsed(ms))),
		_ => None,
	}
}

fn attempt(state: &HostState) -> Option<u32> {
	match state {
		HostState::Reconnecting { attempt, .. } => Some(*attempt),
		_ => None,
	}
}

fn held(app: &Tern, pane: u64) -> u32 {
	#[cfg(native)]
	{
		app.session.held_keys(pane)
	}
	#[cfg(wasm)]
	{
		let _ = (app, pane);
		0
	}
}

/// `ms` as the title's line says it: `4s`, `1m 05s`.
fn elapsed(ms: f64) -> String {
	let secs = (ms / 1000.0) as u64;
	if secs < 60 {
		format!("{secs}s")
	} else {
		tr!("stage.link.m_s", secs_60 = secs / 60, secs_60_2 = format!("{:02}", secs % 60))
	}
}

/// These four slots live under two different parents: the title's subline
/// and the window card. Their templates own the dynamic text and buttons.
fn controls(app: &mut Tern, win: NodeId, connection: Option<(HostId, u64, f64)>) {
	let top = phone::top_bar(app);
	let sub = phone::title_sub(app);
	let host = connection.and_then(|(id, ..)| app.session.host(id));
	let name = host.map_or("", |h| h.name.as_str());
	let ms = connection.map_or(0.0, |(_, _, ms)| ms);
	let failed = host.and_then(|h| failure(&h.link.state, ms));
	let failing = failed.is_some();
	let count = connection.map_or(0, |(_, pane, _)| held(app, pane));
	let busy = app
		.phone_ui
		.link
		.retried
		.is_some_and(|at| app.ui.now - at < BUSY_MS.1);
	let retry = if busy {
		tr!("stage.link.retrying")
	} else {
		tr!("stage.link.retry")
	};
	let aria_busy = if busy { "true" } else { "false" };
	let ago = elapsed(ms);
	let meta = host
		.and_then(|h| attempt(&h.link.state))
		.map(|a| tr!("stage.link.try", a = a, value_2 = ago.as_str()));
	let meta = meta.as_deref().unwrap_or(&ago);
	let why = failed.as_deref().unwrap_or_default();
	let keys = tr!("stage.link.held_keys", count = count);
	let ui = &mut app.ui;
	let fails_now = failing && !ui.has_class(top, "lk-bad");
	ui.toggle_class(app.regions.panel, "lk-lost", host.is_some());
	ui.toggle_class(top, "lk-on", host.is_some());
	ui.toggle_class(top, "lk-bad", failing);
	ui!(retain ui, sub =>
		<span class="ph-link" aria-live="polite">
			<span class="ph-lw">{if failing { name } else { "reconnecting" }}</span>
			<span class="ph-ld" aria-hidden="true">" · "</span>
			<span class="ph-lt">{if failing { "offline" } else { ago.as_str() }}</span>
		</span>
	);
	ui!(retain ui, win =>
		<div class="lk-pill" role="status" hidden={host.is_none() || failing}
			aria-label={tr!("stage.link.reconnecting_to_2", w_name = name, meta = meta)}>
			<span class="lk-ring" aria-hidden="true"/>
			<span class="lk-tx">
				<span class="lk-say">{tr!("stage.link.reconnecting_to", w_name = name)}</span>
				<span class="lk-meta">{meta}</span>
			</span>
			<button class="lk-retry tp-press tp-btn" class:busy={busy} type="button"
				aria-busy={aria_busy} on:click={LinkAction::Retry}>
				<span class="lk-busy" aria-hidden="true"/><span class="lk-rl">{AsRef::<str>::as_ref(&retry)}</span>
			</button>
		</div>
	);
	ui!(retain ui, win =>
		<div class="lk-fail" role="alert" hidden={!failing || app.phone_ui.link.hid}
			aria-label={tr!("stage.link.disconnected_2", w_name = name, why = why)}
			on:pointerdown={|doc, ev| fail_down(doc, ev)} on:pointermove={|doc, ev| fail_move(doc, ev)}
			on:pointerup={|doc, ev| fail_up(doc, ev)} on:pointercancel={|doc, ev| fail_cancel(doc, ev)}>
			<div class="lk-fail-row">
				<span class="lk-fail-ic" aria-hidden="true"><i:server/><span class="lk-fail-k"><i:warn/></span></span>
				<div class="lk-fail-tx">
					<div class="lk-fail-hd">
						<span class="lk-fail-t">{name}</span>
						<span class="lk-fail-s">{tr!("stage.link.disconnected")}</span>
						<span class="lk-fail-ago">{&ago}</span>
					</div>
					<div class="lk-fail-b">{why}</div>
				</div>
			</div>
			<div class="lk-fail-acts">
				<button class="lk-q tp-press tp-btn" type="button"
					on:click={LinkAction::Details}>{tr!("stage.link.details")}</button>
				<button class="lk-p tp-press tp-btn" class:busy={busy} type="button"
					aria-busy={aria_busy} on:click={LinkAction::Retry}>
					<span class="lk-busy" aria-hidden="true"/><span class="lk-rl">{retry}</span>
				</button>
			</div>
		</div>
	);
	let chip = ui!(retain ui, win =>
		<button class="lk-keys tp-press" type="button" hidden={count == 0} aria-haspopup="menu"
			aria-label={tr!("stage.link.wait_for_send_or_drop_them", keys = &keys, w_name = name)}
			on:click={|doc, ev| {
				ev.stop();
				doc.emit(ev.current, LinkAction::Keys(ev.current));
			}}>
			<i:pause/><span class="lk-keys-t">{tr!("stage.link.typing_waits_for", w_name = name, keys = &keys)}</span>
		</button>
	);
	if count > 0 {
		place_keys(app, chip);
	}
	if fails_now {
		touch::haptic(app, Haptic::Error);
	}
}

/// Keeps the held keys' chip over the key row (or the window's foot).
fn place_keys(app: &mut Tern, keys: NodeId) {
	let vh = app.ui.viewport.h;
	let row = app
		.ui
		.get_element_by_id("tn-ph-keys")
		.filter(|&n| app.ui.attr(n, "hidden").is_none())
		.map(|n| app.ui.rect(n).raw())
		.filter(|r| r.h > 0.0 && r.y < vh);
	match row {
		Some(r) => {
			app.ui.style(keys).set(P::Bottom, vh - r.y + 10.0);
		},
		None => {
			app.ui.style(keys).clear(P::Bottom);
		},
	}
}

/// Retry: the host connects again now; the button goes busy in place.
fn retry(app: &mut Tern) {
	let Some((host, _)) = lost(app).map(|(h, p)| (h.id, p)) else {
		return;
	};
	touch::haptic(app, Haptic::Light);
	app.phone_ui.link.retried = Some(app.ui.now);
	#[cfg(native)]
	app.session.retry_host(host);
	#[cfg(wasm)]
	let _ = host;
	// Busy at least a moment, and no longer than its news takes.
	let win = window(app);
	for delay in [BUSY_MS.0, BUSY_MS.1] {
		app.ui.after_for(win, delay, move |doc| {
			doc.emit(win, LinkAction::Sync);
		});
	}
	app.render();
}

/// Details: the host's page.
fn details(app: &mut Tern) {
	let Some(host) = lost(app).map(|(h, _)| h.id) else {
		return;
	};
	open_host(app, host);
}

/// Opens host `host`'s page in Settings (its connection, the full error to
/// copy, Retry now, New session, Switch host, Disconnect…).
fn open_host(app: &mut Tern, host: HostId) {
	super::prefs::open_host(app, host);
}

/// A press on the held keys' chip: Drop them (they go when the link is back
/// unless dropped).
fn keys_menu(app: &mut Tern, anchor: NodeId) {
	let Some((_, pane)) = lost(app) else { return };
	touch::haptic(app, Haptic::Selection);
	let r = app.ui.rect(anchor).raw();
	let drop = tr!("stage.link.drop_held_keys", count = held(app, pane));
	let items = vec![
		stencil_kit::MenuItem::new(drop)
			.lead(Icon::Trash)
			.danger()
			.on_click(move |doc| {
				crate::view::defer(doc, move |app| {
					#[cfg(native)]
					app.session.drop_held(pane);
					#[cfg(wasm)]
					let _ = pane;
					touch::haptic(app, Haptic::Rigid);
					app.render();
				});
			}),
	];
	menus::open_at(app, r.x, r.y - 8.0, items);
}

#[derive(Clone, Copy)]
struct FailPress(f32);

/// A press on the failure banner may become a swipe up that hides it.
fn fail_down(doc: &mut Document, ev: &mut Event) {
	if ev.button != PointerButton::Primary {
		return;
	}
	doc.set_state(ev.current, FailPress(ev.y));
}

/// The banner follows a finger going up, resisting a little going down.
fn fail_move(doc: &mut Document, ev: &mut Event) {
	let Some(FailPress(y0)) = doc.state::<FailPress>(ev.current).copied() else {
		return;
	};
	let dy = ev.y - y0;
	let y = if dy > 0.0 { dy * 0.2 } else { dy };
	let fail = ev.current;
	doc.add_class(fail, "held");
	doc.style(fail).set(P::Transform, Transform::translate_y(y));
}

/// Let go: past [`HIDE`] up it hides, short of that it springs back.
fn fail_up(doc: &mut Document, ev: &mut Event) {
	let Some(FailPress(y0)) = doc.take_state::<FailPress>(ev.current) else {
		return;
	};
	let fail = ev.current;
	doc.remove_class(fail, "held");
	doc.style(fail).clear(P::Transform);
	if y0 - ev.y >= HIDE {
		ev.prevent();
		doc.emit(fail, LinkAction::Hide);
	}
}

/// The press went away: the banner springs back.
fn fail_cancel(doc: &mut Document, ev: &mut Event) {
	doc.take_state::<FailPress>(ev.current);
	let fail = ev.current;
	doc.remove_class(fail, "held");
	doc.style(fail).clear(P::Transform);
}

/// The link for `state`: the host lost in sight, its words, the time and the
/// held keys.
pub fn state(app: &Tern) -> serde_json::Value {
	let Some((host, pane)) = lost(app) else {
		return serde_json::Value::Null;
	};
	let ms = app
		.phone_ui
		.link
		.since
		.filter(|(id, _)| *id == host.id)
		.map_or(0.0, |(_, since)| (app.ui.now - since).max(0.0));
	serde_json::json!({
		"host": host.name,
		"failed": failure(&host.link.state, ms),
		"attempt": attempt(&host.link.state),
		"seconds": (ms / 1000.0) as u64,
		"held": held(app, pane),
		"hidden": app.phone_ui.link.hid,
	})
}

// ------------------------------------------------------------------ the
// reconnecting welcome

/// The host a relaunch reconnects to, for the phone's welcome
/// ([`Session::returning`]).
pub fn cold_host(s: &Session) -> Option<&Host> {
	s.returning()
}

/// Mounts the welcome's reconnecting card into `hello` (before `before`);
/// returns it and its title, which the shell names
/// ([`super::phone`]'s welcome toggles them).
pub fn mount_cold(app: &mut Tern, hello: NodeId, before: NodeId) -> (NodeId, NodeId) {
	let ui = &mut app.ui;
	let root = ui!(retain ui, hello => <div class="hl-card hl-wait lk-cold" role="status" hidden/>);
	ui.insert_before(hello, root, Some(before));
	let title = cold_card(ui, root, cold_host(&app.session));
	ui.set_text(title, &tr!("stage.link.connecting"));
	(root, title)
}

/// The shell owns the heading and toggles this card with the welcome steps.
fn cold_card(ui: &mut Document, root: NodeId, host: Option<&Host>) -> NodeId {
	let name = host.map_or("", |h| h.name.as_str());
	let failed = host.is_some_and(|h| matches!(h.link.state, HostState::Failed(_)));
	let state = host.map(|h| match &h.link.state {
		HostState::Failed(error) => error.clone(),
		state => state.describe(),
	});
	let who = host
		.and_then(|h| h.link.identity.as_ref())
		.map(|i| format!("@{}", i.acting().user));
	let lead = if failed {
		tr!("stage.link.host_no_answer", host = name)
	} else {
		tr!("stage.link.your_sessions_resume_as_soon_as_answers", c_name = name)
	};
	let mut title = NodeId::default();
	let mut mark = NodeId::default();
	ui!(patch ui, root =>
		<div class="hl-card hl-wait lk-cold" class:failed={failed} role="status">
			<span class="lk-cold-ring" aria-hidden="true">
				<span ref={&mut mark} class="lk-cold-mark">{hosts::initial(name)}</span>
			</span>
			<h1 ref={&mut title} id="tn-hello-w" class="hl-t"/>
			<p class="hl-lead">{lead}</p>
			<dl class="lk-facts">
				<div class="lk-fact"><dt>{tr!("stage.link.host")}</dt><dd>{host.map(Host::address)}</dd></div>
				<div class="lk-fact"><dt>{tr!("stage.link.status")}</dt><dd class:bad={failed}>{state}</dd></div>
				<div class="lk-fact" hidden={who.is_none()}><dt>{tr!("stage.link.signed_in_as")}</dt><dd>{who}</dd></div>
			</dl>
			<div class="lk-cold-acts">
				<button class="lk-q tp-press tp-btn" type="button"
					on:click={|doc, _| super::defer(doc, |app| Command::SwitchHost.run(app))}>{tr!("stage.link.switch_host")}</button>
				<button class="lk-p tp-press tp-btn" class:busy={!failed} type="button"
					aria-busy={if failed { "false" } else { "true" }}
					on:click={|doc, _| super::defer(doc, cold_retry)}>
					<span class="lk-busy" aria-hidden="true"/>
					<span class="lk-rl">{if failed { tr!("stage.link.retry_now") } else { tr!("stage.link.connecting") }}</span>
				</button>
			</div>
		</div>
	);
	ui.style(mark)
		.set(P::BackgroundImage, stencil_kit::avatar_background(name));
	title
}

/// Retry now: a host that failed to come back connects again.
pub(in crate::view) fn cold_retry(app: &mut Tern) {
	let Some(host) = cold_host(&app.session)
		.filter(|h| matches!(h.link.state, HostState::Failed(_)))
		.map(|h| h.id)
	else {
		return;
	};
	touch::haptic(app, Haptic::Light);
	#[cfg(native)]
	app.session.retry_host(host);
	#[cfg(wasm)]
	let _ = host;
	app.render();
}
