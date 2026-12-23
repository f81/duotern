//! The in-app scanner (`#scandlg`, `styles/scan.css`).
//!
//! The camera's live picture in a square, read for a "Connect from mobile"
//! code ([`crate::daemon::remote::pair`]) that pairs with the host it names
//! ([`super::pair::open_url`]). Opening it mounts it the first time, asks for
//! the camera permission when the app lacks it, then starts the camera
//! ([`stencil_platform::camera`]). Each frame is read on the camera's thread
//! ([`read`]); the latest frame's pixels and the first pairing link found wait
//! in an [`Inbox`] for the next poll, which writes the pixels into the
//! preview's image in place, or closes the sheet and pairs. Codes that are not
//! pairing links say so under the picture. Closing stops the camera.
//!
//! On the phone it is a phone sheet ("Pair a computer",
//! `styles/phone-settings-pair.css`): the picture in a rounded frame under
//! corner brackets that breathe while searching, a status pill, how to show
//! the code, and "Add a host by address" in the foot. A code read does not
//! pair at once: the picture freezes, the brackets turn green and a card
//! names the computer, the account, its host key and the code's time left,
//! over Cancel (scan again) and Pair.

use std::sync::Arc;

use parking_lot::Mutex;
use stencil_encoding::base64::{Engine as _, URL_SAFE_NO_PAD};
use stencil_i18n::tr;
use stencil_platform::camera::{self, Camera, CameraConfig, CameraError, Crop, Frame};
use stencil_ui::{
	ImageKey, NodeId, PaintCx, Painted,
	gfx::{self, Radii, Rect, Sampling},
	ui,
};
use tern_icons::Icon;

use super::{
	Tern,
	phone_sheet::{self, Spec},
	services::Capability,
	stage,
	touch::{self, Haptic},
};
use crate::daemon::remote::pair::{Link, SECRET_LEN, is_pair_link, sample_host};

const SCAN: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/scan.css");

pub(in crate::view) fn install(app: &mut Tern) {
	app.subscribe(app.stage.root(), &[Capability::Scan], poll);
}

/// How long "That's not a Tern code" stays after the last such frame (ms).
const OTHER_MS: f64 = 2500.0;
/// The Unix time a headless window's code countdown starts from.
const HEADLESS_NOW: i64 = 1_791_000_000;

/// The scanner's frames: the center square, as luma to read and RGBA to
/// show, at most 720 px (enough for a code across a third of the picture,
/// little enough to convert every frame).
const CAMERA: CameraConfig =
	CameraConfig { crop: Crop::CenterSquare, max_side: 720, luma: true, rgba: true };

/// The sheet's state.
#[derive(Default)]
pub struct Sheet {
	/// The active camera painter and owner of its image.
	feed:   Option<NodeId>,
	/// The registered dismissal layer.
	layer:  Option<stencil_kit::AttachedPopover>,
	/// What it shows.
	phase:  Phase,
	/// The camera, while it runs.
	camera: Option<Camera>,
	/// What the camera's thread hands over; a fresh one each opening, so
	/// nothing from an earlier one lands.
	inbox:  Arc<Mutex<Inbox>>,
	/// The preview's image and its side, once a frame came.
	image:  Option<(ImageKey, u32)>,
	/// The temporary "not a Tern code" hint.
	other:  bool,
	/// What had focus before it opened.
	prev:   Option<NodeId>,
	/// The phone sheet's content slots while it is open.
	phone:  Option<phone_sheet::Parts>,
	/// The code read on the phone, waiting for Pair or Cancel.
	found:  Option<Found>,
	/// Seconds counted since a code was found (a headless window's clock).
	ticks:  i64,
}

#[derive(Clone, Copy)]
enum ScanAction {
	Close,
	Retry,
	ByAddress,
	Cancel,
	Pair,
	ClearOther,
	Tick,
}

/// The painter and the actions live for this visit to the scanner.
fn mount_feed(app: &mut Tern, root: NodeId, feed: NodeId) {
	app.scan.feed = Some(feed);
	app.ui.set_painted(feed, Feed(None));
	app.ui.on_action::<ScanAction>(root, move |doc, &action| {
		super::defer(doc, move |app| {
			if app.scan.feed != Some(feed) {
				return;
			}
			match action {
				ScanAction::Close => close(app),
				ScanAction::Retry => start(app),
				ScanAction::ByAddress => by_address(app),
				ScanAction::Cancel => cancel(app),
				ScanAction::Pair => pair(app),
				ScanAction::ClearOther => {
					app.scan.other = false;
					sync(app);
				},
				ScanAction::Tick => {
					app.scan.ticks += 1;
					sync_phone(app);
				},
			}
		});
		true
	});
}

/// A code read on the phone, waiting for Pair or Cancel.
struct Found {
	/// The link as read.
	url:     String,
	/// What the user is being asked to trust.
	name:    String,
	user:    String,
	key:     String,
	/// When its code stops working (Unix seconds), when it says.
	expires: Option<i64>,
	/// The system opened it (no camera ran): Cancel closes the sheet.
	linked:  bool,
}

/// What the sheet shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Phase {
	/// Waiting for the user to answer the system's permission prompt.
	#[default]
	Asking,
	/// The camera is starting.
	Starting,
	/// Its picture shows.
	Live,
	/// The user did not let Tern use the camera.
	Denied,
	/// The camera failed, why.
	Failed(String),
}

/// What the camera's thread and the permission prompt hand to the UI.
#[derive(Default)]
struct Inbox {
	/// The latest frame's side and premultiplied RGBA.
	frame:  Option<(u32, Vec<u8>)>,
	/// The first pairing link read.
	link:   Option<String>,
	/// A code that is not a pairing link was read.
	other:  bool,
	/// The permission prompt's answer.
	access: Option<bool>,
}

/// What a frame holds.
#[derive(Debug, PartialEq, Eq)]
enum Read {
	/// A pairing link.
	Pair(String),
	/// Only codes that are not.
	Other,
}

/// Opens the scanner (mounting it the first time) and starts the camera,
/// asking for the permission first when the app lacks it.
pub fn open(app: &mut Tern) {
	if super::phone::on(app) {
		open_phone(app);
		return;
	}
	if app.scan.layer.is_none() {
		app.scan.prev = app.ui.focused();
	}
	start(app);
}

/// Asks for the camera, or starts it once the app may use it.
fn start(app: &mut Tern) {
	let inbox = Arc::new(Mutex::new(Inbox::default()));
	app.scan.inbox = Arc::clone(&inbox);
	if !camera::present() {
		app.scan.phase = Phase::Failed(CameraError::Unsupported.to_string());
	} else if camera::access() {
		run(app);
	} else {
		app.scan.phase = Phase::Asking;
		let wake = app.service_wake(Capability::Scan);
		camera::request_access(move |granted| {
			inbox.lock().access = Some(granted);
			wake.wake();
		});
	}
	sync(app);
}

/// Starts the camera, its frames read on its thread.
fn run(app: &mut Tern) {
	let inbox = Arc::clone(&app.scan.inbox);
	let wake = app.service_wake(Capability::Scan);
	let sink = move |frame: Frame| {
		let read = read(&frame.luma, frame.width as usize);
		let mut held = inbox.lock();
		held.frame = Some((frame.width, frame.rgba));
		match read {
			Some(Read::Pair(link)) => {
				held.link.get_or_insert(link);
			},
			Some(Read::Other) => held.other = true,
			None => {},
		}
		drop(held);
		wake.wake();
	};
	app.scan.phase = match camera::open(CAMERA, sink) {
		Ok(camera) => {
			app.scan.camera = Some(camera);
			Phase::Starting
		},
		Err(CameraError::Denied) => Phase::Denied,
		Err(error) => {
			tracing::warn!(%error, "the scanner's camera did not start");
			Phase::Failed(error.to_string())
		},
	};
}

/// The codes in a square `side`-pixel luma frame: the first pairing link,
/// else whether any other code was read.
fn read(luma: &[u8], side: usize) -> Option<Read> {
	if side == 0 || luma.len() < side * side {
		return None;
	}
	let mut image =
		rqrr::PreparedImage::prepare_from_greyscale(side, side, |x, y| luma[y * side + x]);
	let mut other = false;
	for grid in image.detect_grids() {
		match grid.decode() {
			Ok((_, text)) if is_pair_link(&text) => return Some(Read::Pair(text.trim().to_owned())),
			Ok(_) => other = true,
			Err(_) => {},
		}
	}
	other.then_some(Read::Other)
}

/// Applies what the camera's thread and the permission prompt handed over.
fn poll(app: &mut Tern) {
	let Some(feed) = app.scan.feed else {
		return;
	};
	let mut inbox = app.scan.inbox.lock();
	let frame = inbox.frame.take();
	let link = inbox.link.take();
	let other = std::mem::take(&mut inbox.other);
	let access = inbox.access.take();
	drop(inbox);
	if let Some(link) = link {
		tracing::info!("the scanner read a pairing code");
		if app.scan.phone.is_some() {
			found(app, link);
			return;
		}
		close(app);
		super::pair::open_url(app, &link);
		return;
	}
	let answered = access.filter(|_| app.scan.phase == Phase::Asking);
	match answered {
		Some(true) => run(app),
		Some(false) => app.scan.phase = Phase::Denied,
		None => {},
	}
	let mut changed = answered.is_some();
	if let Some((side, rgba)) = frame {
		upload(app, feed, side, rgba);
		if app.scan.phase == Phase::Starting {
			app.scan.phase = Phase::Live;
			changed = true;
		}
	}
	if other {
		app.scan.other = true;
	}
	if changed || other {
		sync(app);
	}
}

/// Writes a frame into the preview's image, making the image when the
/// frame's size changed.
fn upload(app: &mut Tern, feed: NodeId, side: u32, rgba: Vec<u8>) {
	if let Some((key, at)) = app.scan.image
		&& at == side
	{
		let region = gfx::ImageRegion { x: 0, y: 0, width: side, height: side };
		app.ui.update_image(key, region, &rgba, side as usize * 4);
		return;
	}
	let data = gfx::ImageData {
		width:  side,
		height: side,
		format: gfx::ImageFormat::Rgba8Premul,
		bytes:  rgba,
	};
	let key = match app.scan.image.take() {
		Some((old, _)) => app.ui.replace_image_for(feed, old, data),
		None => app.ui.add_image_for(feed, data),
	};
	app.scan.image = Some((key, side));
	app.ui.update_painted(feed, |f: &mut Feed| f.0 = Some(key));
}

/// Stops the camera and lets go of its picture and pending notes.
fn stop(app: &mut Tern) {
	app.scan.camera = None;
	app.scan.inbox = Arc::default();
	app.scan.other = false;
	if let (Some(feed), Some((key, _))) = (app.scan.feed.take(), app.scan.image.take()) {
		app.ui.release_image_for(feed, key);
	}
}

/// Closes the sheet and stops the camera.
fn close(app: &mut Tern) {
	let Some(layer) = app.scan.layer.take() else {
		return;
	};
	layer.close(&mut app.ui);
	stop(app);
	desktop(app, false);
	app.ui.blur();
	app.render();
	let prev = app.scan.prev.take();
	stage::return_focus(app, prev);
}

/// What the phase says over the frame while there is no picture.
fn status(phase: &Phase) -> std::borrow::Cow<'_, str> {
	match phase {
		Phase::Asking => tr!("stage.scan.ask_for_camera"),
		Phase::Starting => tr!("stage.scan.starting_camera"),
		Phase::Live => "".into(),
		Phase::Denied => {
			tr!("stage.scan.camera_denied")
		},
		Phase::Failed(why) => why.as_str().into(),
	}
}

/// Patches the active sheet only for a phase or hint change, never for a
/// stream of ordinary camera frames.
fn sync(app: &mut Tern) {
	if app.scan.phone.is_some() {
		sync_phone(app);
	} else {
		desktop(app, true);
	}
}

fn clear_later(ui: &mut stencil_ui::Document, hint: NodeId) {
	ui.debounce(hint, OTHER_MS, move |doc| {
		doc.emit(hint, ScanAction::ClearOther);
	});
}

/// Keep the backdrop mounted. Its live children, including the painter and
/// the hint timer, belong only to the current opening.
fn desktop(app: &mut Tern, open: bool) {
	let phase = &app.scan.phase;
	let live = *phase == Phase::Live;
	let bad = matches!(phase, Phase::Denied | Phase::Failed(_));
	let other = app.scan.other;
	let mut dialog = NodeId::default();
	let mut feed = NodeId::default();
	let mut hint = NodeId::default();
	let mut close_btn = NodeId::default();
	let ui = &mut app.ui;
	let body = ui.body();
	let root = ui!(retain ui, body =>
		<div id="scandlg" class="tn-sc-back" hidden={!open}>
			if open {
				<div ref={&mut dialog} class="tn-sc" role="dialog" aria-label={tr!("stage.scan.scan_a_pairing_code")}>
					<div class="tn-sc-view">
						<div ref={&mut feed} class="tn-sc-feed" class:live={live} role="img" aria-label={tr!("stage.scan.camera")}/>
						<span class="tn-sc-aim" aria-hidden="true"/>
						<div class="tn-sc-status" role="status" hidden={live} class:bad={bad}>{status(phase)}</div>
						<div class="tn-sc-tip" hidden={!live}>
							<span ref={&mut hint} class="tn-sc-hint" class:other={other} aria-live="polite">
								{if other { tr!("stage.scan.that_s_not_a_tern_pairing_code") } else { tr!("stage.scan.hold_the_code_inside_the_frame") }}
							</span>
						</div>
					</div>
					<div class="tn-sc-body">
						<div class="tn-sc-t">{tr!("stage.scan.scan_a_code")}</div>
						<div class="tn-sc-s">{tr!("stage.scan.on_your_computer_choose")}<b>{tr!("stage.scan.connect_from_mobile")}</b>{tr!("stage.scan.in_tern_s_command_palette")}</div>
					</div>
					<div class="tn-sc-foot">
						<button ref={&mut close_btn} class="btn" on:click={ScanAction::Close}>{tr!("stage.scan.cancel")}</button>
						<button class="btn accent" hidden={!(bad && camera::present())} on:click={ScanAction::Retry}>{tr!("stage.scan.try_again")}</button>
					</div>
				</div>
			}
		</div>
	);
	if !open {
		return;
	}
	if other {
		clear_later(ui, hint);
	}
	if app.scan.layer.is_none() {
		ui.attach_component_sheets(root, "tn-scan", &[SCAN]);
		ui.set_focus_boundary(dialog, true);
		app.scan.layer = Some(
			stencil_kit::Popover::new()
				.dismiss(stencil_kit::PopoverDismiss::Light { invoker: None })
				.attach_with(ui, dialog, |doc| super::defer(doc, close)),
		);
		ui.focus(close_btn);
		mount_feed(app, dialog, feed);
	}
}

// ------------------------------------------------------------------ phone

/// Opens the phone's "Pair a computer" sheet and starts the camera.
fn open_phone(app: &mut Tern) {
	if mount_phone(app) {
		start(app);
	}
}

/// Opens the phone's "Pair a computer" sheet; `false` when it was open
/// already or did not open (off the phone shell).
fn mount_phone(app: &mut Tern) -> bool {
	if app.scan.phone.is_some() {
		return false;
	}
	let spec = Spec::new(tr!("stage.scan.pair_a_computer"))
		.large_only()
		.class("tn-pp")
		.skins(&[crate::view::prefs::PHONE_SETTINGS_PAIR])
		.on_close(closed_phone);
	phone_sheet::open(app, spec, |app, parts| {
		app.scan.phone = Some(parts);
		sync_phone(app);
	});
	app.scan.phone.is_some()
}

/// Asks on the phone whether to pair with the host pairing link `url` names.
///
/// The system opened the link (the camera app read it, a page linked to
/// it): the sheet shows its confirm card, no camera running. Pair pairs
/// ([`super::pair::confirmed`]); Cancel closes the sheet. Phone shell only.
pub fn confirm(app: &mut Tern, url: String) {
	mount_phone(app);
	found(app, url);
	if let Some(f) = app.scan.found.as_mut() {
		f.linked = true;
	}
}

/// The sheet closed, however: the camera stops and a waiting code goes.
fn closed_phone(app: &mut Tern) {
	app.scan.found = None;
	app.scan.phone = None;
	stop(app);
}

/// Patches the phone sheet's two content slots. A confirmation keeps the
/// live preview node (its last frame) but replaces the instructions.
fn sync_phone(app: &mut Tern) {
	let Some(parts) = app.scan.phone else {
		return;
	};
	let phase = &app.scan.phase;
	let found = app.scan.found.as_ref();
	let live = *phase == Phase::Live || found.is_some();
	let bad = matches!(phase, Phase::Denied | Phase::Failed(_));
	let other = app.scan.other;
	let remaining = found
		.and_then(|f| f.expires)
		.map(|expires| expires - now(app));
	let expired = remaining.is_some_and(|rest| rest <= 0);
	let mut feed = NodeId::default();
	let mut hint = NodeId::default();
	let mut left = NodeId::default();
	let ui = &mut app.ui;
	ui!(patch ui, parts.page =>
		<div>
			<div class="tn-pp-view">
				<div ref={&mut feed} class="tn-pp-feed" class:live={live} role="img" aria-label={tr!("stage.scan.camera")}/>
				<span class="tn-pp-aim" class:live={live && found.is_none()} class:found={found.is_some()} aria-hidden="true"/>
				<div class="tn-pp-status" class:bad={bad} role="status" hidden={live}>
					<p class="tn-pp-why">{status(phase)}</p>
					<button class="tn-pp-retry tp-press tp-btn" type="button" hidden={!(bad && camera::present())}
						on:click={ScanAction::Retry}>{tr!("stage.scan.try_again")}</button>
				</div>
				<div class="tn-pp-pill" class:found={found.is_some()} hidden={!live}>
					<span class="tn-pp-pi" aria-hidden="true" hidden={found.is_some()}><i:scan-qr/></span>
					<span class="tn-pp-pi ok" aria-hidden="true" hidden={found.is_none()}><i:check/></span>
					if let Some(f) = found {
						<span aria-live="polite">{tr!("stage.scan.s_code", name = f.name.as_str())}</span>
					} else {
						<span ref={&mut hint} aria-live="polite" class:other={other}>
							{if other { tr!("stage.scan.that_s_not_a_tern_code") } else { tr!("stage.scan.looking_for_a_tern_code") }}
						</span>
					}
				</div>
			</div>
			if let Some(f) = found {
				<div class="tn-pp-card" role="group" aria-label={tr!("stage.scan.pair_with", name = f.name.as_str())}>
					<div class="tn-pp-who">
						<span class="tn-pp-ic" aria-hidden="true"><i:laptop/></span>
						<div class="tn-pp-id">
							<div class="tn-pp-t">{tr!("stage.scan.pair_with", name = f.name.as_str())}</div>
							<div class="tn-pp-m">{format!("{}@{}", f.user, f.name)}</div>
						</div>
					</div>
					<div class="ps-group tn-pp-rows">
						<div class="ps-row"><span class="ps-lbl">{tr!("stage.scan.acts_as")}</span><span class="ps-val">{f.user.as_str()}</span></div>
						<div class="ps-row"><span class="ps-lbl">{tr!("stage.scan.host_key")}</span><span class="ps-val">{f.key.as_str()}</span></div>
						if let Some(rest) = remaining {
							<div class="ps-row">
								<span class="ps-lbl">{tr!("stage.scan.code")}</span>
								<span ref={&mut left} class="ps-val tn-pp-left" class:out={expired}>
									{if expired { tr!("stage.scan.expired").into_owned() } else { format!("{}:{:02} left", rest / 60, rest % 60) }}
								</span>
							</div>
						}
					</div>
					<p class="tn-pp-note">{tr!("stage.scan.phone_access", name = f.name.as_str())}</p>
				</div>
			} else {
				<div class="tn-pp-steps">
					<div class="tn-pp-step"><span class="tn-pp-n">"1"</span><span>{tr!("stage.scan.on_your_computer_open_tern_and_choose")}<b>{tr!("stage.scan.connect_from_mobile")}</b>{tr!("stage.scan.settings_hosts_or_the_palette")}</span></div>
					<div class="tn-pp-step"><span class="tn-pp-n">"2"</span><span>{tr!("stage.scan.point_this_phone_at_the_code_it")}</span></div>
				</div>
			}
		</div>
	);
	ui!(patch ui, parts.foot =>
		<footer>
			if found.is_some() {
				<div class="tn-pp-confirm">
					<button class="tn-pp-alt tp-press" type="button" on:click={ScanAction::Cancel}>{tr!("stage.scan.cancel")}</button>
					<button class="ps-primary tn-pp-pair" type="button" disabled={expired} on:click={ScanAction::Pair}>
						<i:link/>{tr!("stage.scan.pair_action")}
					</button>
				</div>
			} else {
				<button class="tn-pp-alt tp-press" type="button" on:click={ScanAction::ByAddress}>
					<i:server/>{tr!("stage.scan.add_host")}
				</button>
			}
		</footer>
	);
	if other {
		clear_later(ui, hint);
	}
	if remaining.is_some() && !expired {
		ui.debounce(left, 1000.0, move |doc| {
			doc.emit(left, ScanAction::Tick);
		});
	}
	if app.scan.feed.is_none() {
		mount_feed(app, parts.root, feed);
	}
}

/// A pairing code was read on the phone: the picture freezes, the brackets
/// close in green and the confirm card names what Pair would do. A link
/// Tern can't use says why on the toast pairing gives.
fn found(app: &mut Tern, url: String) {
	if app.scan.phone.is_none() {
		return;
	}
	let Ok(link) = Link::parse(&url) else {
		touch::haptic(app, Haptic::Error);
		phone_sheet::close(app);
		super::pair::open_url(app, &url);
		return;
	};
	// The last frame stays: nothing updates it until Cancel.
	app.scan.camera = None;
	app.scan.inbox = Arc::default();
	app.scan.other = false;
	touch::haptic(app, Haptic::Medium);
	app.scan.found = Some(Found {
		url,
		name: link.name,
		user: link.user,
		key: short_key(&link.fingerprint),
		expires: link.expires,
		linked: false,
	});
	sync_phone(app);
}

/// A fingerprint shortened to its head and tail: `SHA256:q3Yk…Q2wM`.
fn short_key(fingerprint: &str) -> String {
	let (kind, hash) = fingerprint.split_once(':').unwrap_or(("", fingerprint));
	let chars: Vec<char> = hash.chars().collect();
	if chars.len() <= 10 {
		return fingerprint.to_owned();
	}
	let head: String = chars[..4].iter().collect();
	let tail: String = chars[chars.len() - 4..].iter().collect();
	if kind.is_empty() {
		format!("{head}…{tail}")
	} else {
		format!("{kind}:{head}…{tail}")
	}
}

/// The time a code's countdown counts from: the clock, or in a headless
/// window a fixed start and the seconds counted since.
fn now(app: &Tern) -> i64 {
	if app.session.is_ephemeral() {
		HEADLESS_NOW + app.scan.ticks
	} else {
		jiff::Timestamp::now().as_second()
	}
}

/// Cancel: the waiting code goes and the camera looks again, or for a code
/// the system opened the sheet closes.
fn cancel(app: &mut Tern) {
	let Some(f) = app.scan.found.take() else {
		return;
	};
	if f.linked {
		phone_sheet::close(app);
	} else {
		start(app);
	}
}

/// Pair: the sheet closes and the phone pairs with the waiting code's host.
fn pair(app: &mut Tern) {
	if app
		.scan
		.found
		.as_ref()
		.and_then(|f| f.expires)
		.is_some_and(|at| at <= now(app))
	{
		sync_phone(app);
		return;
	}
	let Some(f) = app.scan.found.take() else {
		return;
	};
	touch::haptic(app, Haptic::Success);
	phone_sheet::close(app);
	super::pair::confirmed(app, &f.url);
}

/// Add a host by address: the Add host flow instead.
fn by_address(app: &mut Tern) {
	phone_sheet::close(app);
	super::hosts::open_dialog(app, "");
}

/// Shows the phone scanner as having read a code for `address`
/// (`user@name`, the sample host key), without a camera.
///
/// Its code expires `left` seconds from now (`0`: the link does not say);
/// scenarios
/// stage the confirm card with it.
///
/// # Errors
/// Off the phone shell, or when `address` is not `user@name`.
pub fn stage_code(app: &mut Tern, address: &str, left: u64) -> Result<(), String> {
	if !super::phone::on(app) {
		return Err(tr!("stage.scan.phone_scanner_only").into_owned());
	}
	let (user, name) = address
		.split_once('@')
		.ok_or_else(|| format!("{address} is not user@name"))?;
	open_phone(app);
	let (id, fingerprint) = sample_host();
	let link = Link {
		id,
		fingerprint,
		name: name.to_owned(),
		user: user.to_owned(),
		secret: URL_SAFE_NO_PAD.encode([42; SECRET_LEN]),
		expires: (left > 0).then(|| now(app) + left as i64),
		addrs: Vec::new(),
	};
	found(app, link.to_url());
	Ok(())
}

/// The preview's painter: the latest frame covering the content box (the
/// sheet rounds its corners).
struct Feed(Option<ImageKey>);

impl Painted for Feed {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let Some(image) = self.0.and_then(|key| cx.image(key)) else {
			return;
		};
		let side = cx.content.raw().w.max(cx.content.raw().h);
		let rect = Rect::new(
			cx.content.raw().x + (cx.content.raw().w - side) / 2.0,
			cx.content.raw().y + (cx.content.raw().h - side) / 2.0,
			side,
			side,
		);
		cx.scene
			.image(rect, Radii::ZERO, image, 1.0, Sampling::Linear);
	}

	/// The square frame overflows the box on its longer side.
	fn ink(
		&self,
		_border_box: stencil_ui::PxRect<stencil_ui::LocalPx>,
	) -> Option<stencil_ui::PxRect<stencil_ui::LocalPx>> {
		None
	}
}

#[cfg(all(test, hosts))]
mod tests {
	use super::*;

	/// `text` as a QR code in a square luma frame: `scale` pixels a module,
	/// four modules of quiet zone, black on white.
	fn frame(text: &str, scale: usize) -> (Vec<u8>, usize) {
		let code = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).expect("fits");
		let modules = usize::try_from(code.size()).expect("positive");
		let side = (modules + 8) * scale;
		let mut luma = vec![255; side * side];
		for (i, px) in luma.iter_mut().enumerate() {
			let (x, y) = ((i % side) / scale, (i / side) / scale);
			let (Some(x), Some(y)) = (x.checked_sub(4), y.checked_sub(4)) else {
				continue;
			};
			if x < modules && y < modules && code.get_module(x as i32, y as i32) {
				*px = 0;
			}
		}
		(luma, side)
	}

	/// A pairing link in the frame is read back whole; another code is
	/// told apart from none.
	#[test]
	fn the_scanner_reads_pairing_links_and_tells_other_codes_apart() {
		let link = "tern://pair?v=1&id=abc&fp=SHA256:x&name=Studio&user=you&s=c2VjcmV0";
		let (luma, side) = frame(link, 4);
		assert_eq!(read(&luma, side), Some(Read::Pair(link.to_owned())));
		let (luma, side) = frame("https://example.com", 4);
		assert_eq!(read(&luma, side), Some(Read::Other));
		assert_eq!(read(&vec![255; 64 * 64], 64), None);
		assert_eq!(read(&[], 8), None, "a short frame reads nothing");
	}
}
