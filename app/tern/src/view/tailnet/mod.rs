//! Signing in to Tailscale and getting Tern running on a computer of the
//! tailnet: one flow, two surfaces.
//!
//! [`Flow`] holds where the user stands and what each step does; it draws
//! nothing. A surface draws the current [`Screen`]: the phone's sheet
//! ([`sheet`]) or the two-screen hub's pads (`view::duo`). Both press the
//! same [`Does`] buttons and pick the same rows.
//!
//! **Sign-in.** [`crate::tailnet::sign_in`] starts a node whose sign-in link
//! arrives in its status; the screen shows it as a code another device's
//! camera reads, or opens it in the browser here. As soon as the account
//! runs, the computers of the tailnet show; when the window is behind the
//! browser at that moment they show on return ([`phase`]). Giving up a
//! sign-in that never finished deletes its account.
//!
//! **Join.** Picking a computer starts [`Setup::over`] through the tailnet:
//! Tern asks the computer itself first, else logs in over SSH and sets
//! Tern up there. Its events are polled when the window wakes
//! ([`Capability::Tailnet`]); the step it reports (and its last note) shows
//! while it works, and what it needs from the user comes as a screen: the
//! account to log in as, a password, another prompt, a confirmation in the
//! browser. A password lives only until it is handed to the setup. Done,
//! the host is added to the window (saved under its name, as the other
//! ways to add one do) and the flow closes; a computer that is already a
//! host of the window or saved is switched to instead.
//!
//! [`script`] stages any step headless, with accounts and computers that
//! no node backs.

mod script;
pub(in crate::view) mod sheet;

use std::{cell::RefCell, sync::Arc};

use serde_json::{Value as Json, json};
use stencil_i18n::tr;
use stencil_net::tailscale::Node;
use stencil_tailnet::{State, Status};
use stencil_ui::{NodeId, TimerId};
use stencil_window::system::AppPhase;
use tern_icons::Icon;

pub(in crate::view) use self::script::Script;
use super::{
	Tern, defer,
	qr::Qr,
	services::Capability,
	touch::{self, Haptic},
};
use crate::{
	daemon::remote::{
		HostSpec, Over, Setup, SetupAsk, SetupDone, SetupEvent, SetupOptions, SetupStep,
	},
	session::hosts::{LOCAL, Offered},
	tailnet::{self as nodes, Account, Machine},
};

/// The most account names a question offers.
const NAMES: usize = 5;
/// The most characters of a question the computer asks that show.
const QUESTION: usize = 200;
/// How long a sign-in waits for its link before the step says Tailscale
/// does not answer (ms).
const SLOW_MS: f64 = 10_000.0;
/// The narrowest viewport (px) that shows a code beside the words: a phone
/// is held, not scanned.
const WIDE: f32 = 520.0;

/// One step of the flow as either surface draws it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Screen {
	/// Which step.
	pub kind:    Kind,
	/// What it is about.
	pub title:   String,
	/// What it says under the title.
	pub detail:  String,
	/// A link to open with another device's camera.
	pub code:    Option<Arc<Qr>>,
	/// What it offers to pick.
	pub rows:    Vec<Row>,
	/// What getting in to a computer goes through, in order; empty for every
	/// other step.
	pub steps:   Vec<Stage>,
	/// What it asks the user to type.
	pub field:   Option<Field>,
	/// Something runs: no answer is waited for.
	pub busy:    bool,
	/// The detail says what went wrong.
	pub bad:     bool,
	/// Lead first; at most three.
	pub buttons: Vec<Button>,
}

/// Which step a [`Screen`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
	/// Waiting for the user to sign in.
	SignIn,
	/// Waiting for an admin to approve this device.
	Approval,
	/// The tailnet's computers.
	Machines,
	/// Which account to log in as on a computer.
	Account,
	/// A password for it.
	Password,
	/// Tailscale asks to confirm the login in the browser.
	Confirm,
	/// Getting in to a computer.
	Joining,
	/// Getting in failed.
	Failed,
}

impl Kind {
	/// Its name in `state`.
	pub const fn key(self) -> &'static str {
		match self {
			Self::SignIn => "sign-in",
			Self::Approval => "approval",
			Self::Machines => "machines",
			Self::Account => "account",
			Self::Password => "password",
			Self::Confirm => "confirm",
			Self::Joining => "joining",
			Self::Failed => "failed",
		}
	}
}

/// A row of a [`Screen`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
	/// Its icon.
	pub icon:   Icon,
	/// What it is called.
	pub label:  String,
	/// What it says under the label.
	pub detail: String,
	/// Whether it is drawn quieter (a computer that is off).
	pub dim:    bool,
}

/// The text a [`Screen`] asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
	/// What it is called.
	pub label:  String,
	/// Whether what is typed is hidden (a password).
	pub secret: bool,
}

/// One of the steps of getting in, as a [`Screen`] lists them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stage {
	/// What it does ("Install Tern").
	pub label: String,
	/// What it reported last ("Downloading Tern 1.0.2 on spark…"), while it
	/// runs.
	pub note:  String,
	/// Where it stands.
	pub at:    At,
}

/// Where a [`Stage`] stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
	/// It is over.
	Done,
	/// It runs.
	Now,
	/// It waits for the ones before it.
	Next,
}

impl At {
	/// Its name in `state`.
	pub const fn key(self) -> &'static str {
		match self {
			Self::Done => "done",
			Self::Now => "now",
			Self::Next => "next",
		}
	}
}

/// A button of a [`Screen`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
	/// What it says.
	pub label: String,
	/// Its icon, if it has one.
	pub icon:  Option<Icon>,
	/// Whether it is the step's main button.
	pub lead:  bool,
	/// What pressing it does.
	pub does:  Does,
}

/// What a [`Button`] does, as [`press`] takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Does {
	/// Starts signing in to a tailnet, whatever is under way.
	SignIn,
	/// Opens the step's link in the browser.
	Browser,
	/// Answers with what the field holds.
	Submit,
	/// Types another account name.
	Another,
	/// Gets in again, from the start.
	Retry,
	/// Leaves the flow for the surface's own way to take a pairing link.
	Link,
	/// Gives up getting in and shows the computers again.
	Back,
	/// Gives up what is under way and closes the flow.
	Close,
}

/// The flow's state, one per window ([`Tern::tailnet`]).
#[derive(Debug, Default)]
pub struct Flow {
	/// Where it stands; `None` while closed.
	run:    Option<Run>,
	/// The hosts saved on this machine, read when the computers show.
	saved:  Vec<HostSpec>,
	/// The app is behind another (the browser): a sign-in that ran shows
	/// its computers when it returns.
	behind: bool,
	/// The timer that makes a sign-in that waits too long say so, while
	/// one runs.
	timer:  Option<(NodeId, TimerId)>,
	/// The wait for the sign-in link is slow.
	slow:   bool,
	/// The screen the surfaces were last given.
	shown:  Option<Screen>,
	/// The tailnets as the pages that list them last had them.
	listed: Option<Vec<sheet::Listed>>,
	/// The computers the step that lists them drew last: a row picked is the
	/// computer drawn there, whatever the list has become since.
	drawn:  RefCell<Vec<Drawn>>,
}

/// A computer as a row was drawn for it: its account and its node's
/// identity.
pub type Drawn = (u32, String);

impl Drop for Flow {
	/// What a scenario staged ends with its window.
	fn drop(&mut self) {
		nodes::unstage();
	}
}

/// An open flow.
#[derive(Debug)]
struct Run {
	/// Its step.
	step: Step,
}

/// Where the flow stands.
#[derive(Debug)]
enum Step {
	/// An account's sign-in.
	SignIn(SignIn),
	/// A sign-in that could not start, why.
	Unavailable(String),
	/// The computers.
	Machines,
	/// Getting in to one.
	Join(Box<Join>),
}

/// A sign-in the flow follows.
#[derive(Debug)]
struct SignIn {
	/// Its account.
	account: u32,
	/// Whether this flow began it: giving it up deletes it unless it was
	/// signed in to.
	fresh:   bool,
	/// A new link was asked for (a login that ran out or was ended
	/// elsewhere).
	renewed: bool,
	/// The sign-in link's code, with the link it encodes.
	code:    Option<(String, Arc<Qr>)>,
}

impl SignIn {
	/// Follows `account`; `fresh`: this flow began it.
	const fn new(account: u32, fresh: bool) -> Self {
		Self { account, fresh, renewed: false, code: None }
	}
}

/// Getting in to one computer.
#[derive(Debug)]
struct Join {
	/// The account whose tailnet it is on.
	account: u32,
	/// The computer.
	machine: Node,
	/// The account name tried last there, kept for another go.
	user:    Option<String>,
	/// The setup under way (`None`: staged, or it ended).
	setup:   Option<Setup>,
	/// What it shows.
	view:    View,
}

/// What the join shows.
#[derive(Debug)]
enum View {
	/// A step runs.
	Running {
		/// The step it reported last.
		step: Option<SetupStep>,
		/// Its last note.
		note: String,
	},
	/// The setup asks which account to log in as.
	Account {
		/// The one the computer refused.
		refused: Option<String>,
		/// Whether a name is being typed.
		other:   bool,
	},
	/// It asks for the password of `user`.
	Password {
		/// The account.
		user:  String,
		/// The last one did not work.
		retry: bool,
	},
	/// It asks something else the computer's login asked.
	Prompt {
		/// The question.
		text: String,
		/// Whether what is typed may show.
		echo: bool,
	},
	/// It waits for the user to confirm in the browser.
	Confirm {
		/// Where to confirm.
		url:  String,
		/// Its code.
		code: Option<Arc<Qr>>,
	},
	/// It ended short of done, why.
	Failed(String),
}

impl View {
	/// A step that runs, none reported yet.
	const fn running() -> Self {
		Self::Running { step: None, note: String::new() }
	}
}

impl Screen {
	/// A step with nothing on it but its words.
	fn new(kind: Kind, title: impl Into<String>, detail: impl Into<String>) -> Self {
		Self {
			kind,
			title: title.into(),
			detail: detail.into(),
			code: None,
			rows: Vec::new(),
			steps: Vec::new(),
			field: None,
			busy: false,
			bad: false,
			buttons: Vec::new(),
		}
	}
}

/// A button saying `label`.
fn button(label: impl Into<String>, does: Does, lead: bool) -> Button {
	let icon = match does {
		Does::Browser => Some(Icon::Globe),
		Does::Retry => Some(Icon::Refresh),
		Does::Link => Some(Icon::Link),
		_ => None,
	};
	Button { label: label.into(), icon, lead, does }
}

/// Subscribes the flow to what its nodes and setup report.
pub(in crate::view) fn install(app: &mut Tern) {
	app.subscribe(app.stage.root(), &[Capability::Tailnet], poll);
}

// ------------------------------------------------------------ what it knows

/// What account `id` reports.
fn status(id: u32) -> Option<Arc<Status>> {
	nodes::accounts()
		.into_iter()
		.find(|account| account.id == id)
		.map(|account| account.status)
}

/// Whether some tailnet is up.
pub fn signed_in(_: &Tern) -> bool {
	nodes::accounts()
		.iter()
		.any(|account| account.status.state == State::Running)
}

/// Whether the window shows a code another device's camera can read: on
/// two screens or a wide one. A phone is held in the hand, so it signs in
/// in its own browser.
pub(in crate::view) fn scannable(app: &Tern) -> bool {
	app.is_duo() || app.ui.viewport.w >= WIDE
}

/// What Tailscale offers for finding a computer now, for the pages that
/// lead to the flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finds {
	/// Nothing: this build has no library.
	Nothing,
	/// Signing in: no tailnet is up.
	SignIn,
	/// Picking one of the computers of a tailnet that is up.
	Pick,
}

/// What Tailscale offers for finding a computer now.
pub fn finds(app: &Tern) -> Finds {
	if signed_in(app) {
		Finds::Pick
	} else if nodes::available() {
		Finds::SignIn
	} else {
		Finds::Nothing
	}
}

/// What the tailnet `status` belongs to is called: its name, else its
/// user's login.
fn tailnet_of(status: &Status) -> &str {
	if status.tailnet.is_empty() {
		&status.login
	} else {
		&status.tailnet
	}
}

/// The address of the host of this window or saved that `node` of account
/// `account`'s tailnet is, as [`crate::session::Session::add_host`] takes
/// it: by one of its tailnet addresses or its full DNS name, never by the
/// bare name, and not by an address another open tailnet has too (tailnets
/// share the ranges they give out).
fn host_of(app: &Tern, account: u32, node: &Node) -> Option<String> {
	let others: Vec<Account> = nodes::accounts()
		.into_iter()
		.filter(|other| other.id != account)
		.collect();
	let dns = node.dns.trim_end_matches('.').to_ascii_lowercase();
	let is = |spec: &HostSpec| match spec.host.parse::<std::net::IpAddr>() {
		Ok(ip) => {
			let ip = ip.to_canonical();
			node.ips.iter().any(|at| at.to_canonical() == ip)
				&& !others.iter().any(|other| {
					let status = &other.status;
					status.addrs.iter().any(|at| at.to_canonical() == ip)
						|| status
							.peers
							.iter()
							.any(|peer| peer.ips.iter().any(|at| at.to_canonical() == ip))
				})
		},
		Err(_) => {
			let host = spec.host.trim_end_matches('.').to_ascii_lowercase();
			!dns.is_empty()
				&& host == dns
				&& !others.iter().any(|other| {
					other
						.status
						.peers
						.iter()
						.any(|peer| peer.dns.trim_end_matches('.').eq_ignore_ascii_case(&host))
				})
		},
	};
	app.session
		.hosts()
		.iter()
		.filter_map(|host| host.address().parse::<HostSpec>().ok())
		.chain(app.tailnet.saved.iter().cloned())
		.find(is)
		.map(|spec| spec.to_string())
}

/// What tells computer `node` of account `account`'s tailnet from another:
/// its full DNS name when another computer listed (`machines`) has its name,
/// and its owner's login when that is not the account's own (another
/// member's, or one shared in).
fn whose(accounts: &[Account], machines: &[Machine], account: u32, node: &Node) -> Option<String> {
	let login = accounts
		.iter()
		.find(|other| other.id == account)
		.map_or("", |other| other.status.login.as_str());
	let alien = node
		.owner()
		.filter(|owner| !login.is_empty() && !owner.eq_ignore_ascii_case(login));
	let shared = machines
		.iter()
		.filter(|other| other.node.name.eq_ignore_ascii_case(&node.name))
		.count()
		> 1;
	let full = Some(node.dns.as_str()).filter(|dns| shared && !dns.is_empty());
	let told: Vec<&str> = full.into_iter().chain(alien).collect();
	(!told.is_empty()).then(|| told.join(", "))
}

/// [`whose`] for `machine`, among the computers now listed.
pub(in crate::view) fn whose_machine(machine: &Machine) -> Option<String> {
	let accounts = nodes::accounts();
	let machines = nodes::machines(&accounts);
	whose(&accounts, &machines, machine.account, &machine.node)
}

/// [`whose_machine`] for the computer being got in to.
pub(in crate::view) fn joining_whose(app: &Tern) -> Option<String> {
	match app.tailnet.run.as_ref().map(|run| &run.step) {
		Some(Step::Join(join)) => {
			whose_machine(&Machine { account: join.account, node: join.machine.clone() })
		},
		_ => None,
	}
}

/// A computer's `name` with `who` (from [`whose`]) when there is one: what
/// the steps that follow call it, since a password follows.
pub(in crate::view) fn called(name: &str, who: Option<&str>) -> String {
	who.map_or_else(|| name.to_owned(), |who| tr!("tailnet.who", name = name, who = who))
}

/// The computers of the step that lists them, row by row as they were drawn
/// last.
pub(in crate::view) fn drawn(app: &Tern) -> Vec<Drawn> {
	app.tailnet.drawn.borrow().clone()
}

/// The computer drawn as `drawn`, if it is still there.
pub(in crate::view) fn computer(drawn: &Drawn) -> Option<Machine> {
	nodes::machines(&nodes::accounts())
		.into_iter()
		.find(|machine| machine.account == drawn.0 && machine.node.id == drawn.1)
}

/// A question the computer asks, as one plain line of at most
/// [`QUESTION`] characters: line breaks are spaces, other control
/// characters and the ones that turn text around are gone.
fn plain(text: &str) -> String {
	let line: String = text
		.chars()
		.map(|c| if c.is_whitespace() { ' ' } else { c })
		.filter(|c| {
			!c.is_control()
				&& !matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
		})
		.collect();
	line.trim().chars().take(QUESTION).collect()
}

/// Reads the hosts saved on this machine.
fn read_saved(app: &mut Tern) {
	app.tailnet.saved = if app.session.is_ephemeral() {
		Vec::new()
	} else {
		crate::daemon::remote::hosts()
			.into_iter()
			.map(|host| host.spec)
			.collect()
	};
}

/// The steps of getting in, in order, with the one that runs now (the
/// first, before any reported) and what it said last. The words are the
/// desktop dialog's.
fn stages(now: Option<SetupStep>, note: &str) -> Vec<Stage> {
	let steps = [
		(SetupStep::Login, tr!("blocks.hosts.log_in")),
		(SetupStep::Inspect, tr!("blocks.hosts.check_the_host")),
		(SetupStep::Install, tr!("blocks.hosts.install_tern")),
		(SetupStep::Service, tr!("blocks.hosts.start_the_service")),
		(SetupStep::Route, tr!("blocks.hosts.connect")),
	];
	let current = steps
		.iter()
		.position(|(step, _)| Some(*step) == now)
		.unwrap_or(0);
	steps
		.into_iter()
		.enumerate()
		.map(|(at, (_, label))| match at.cmp(&current) {
			std::cmp::Ordering::Less => {
				Stage { label: label.into_owned(), note: String::new(), at: At::Done }
			},
			std::cmp::Ordering::Equal => {
				Stage { label: label.into_owned(), note: note.to_owned(), at: At::Now }
			},
			std::cmp::Ordering::Greater => {
				Stage { label: label.into_owned(), note: String::new(), at: At::Next }
			},
		})
		.collect()
}

/// A system as people write it.
pub(in crate::view) fn os_label(os: &str) -> String {
	match os.to_ascii_lowercase().as_str() {
		"macos" | "osx" => String::from("macOS"),
		"linux" => String::from("Linux"),
		"windows" => String::from("Windows"),
		"freebsd" => String::from("FreeBSD"),
		"openbsd" => String::from("OpenBSD"),
		"netbsd" => String::from("NetBSD"),
		"dragonfly" => String::from("DragonFly"),
		"illumos" => String::from("illumos"),
		"solaris" => String::from("Solaris"),
		_ => os.to_owned(),
	}
}

/// The icon of a computer running `os`.
pub(in crate::view) fn os_icon(os: &str) -> Icon {
	match os.to_ascii_lowercase().as_str() {
		"macos" | "osx" => Icon::Laptop,
		"windows" => Icon::Monitor,
		"linux" => Icon::Server,
		_ => Icon::Cpu,
	}
}

/// The account names to offer: the local part of the tailnet login, the
/// users of hosts used before (`users`), then `root`, and `ubuntu` on a
/// Linux computer; each once, none that was `refused`, at most [`NAMES`].
fn offered_names(
	login: &str,
	users: impl IntoIterator<Item = String>,
	linux: bool,
	refused: Option<&str>,
) -> Vec<String> {
	let local = login
		.split('@')
		.next()
		.unwrap_or_default()
		.to_ascii_lowercase();
	let local = (!local.is_empty()
		&& local
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
	.then_some(local);
	let mut names: Vec<String> = Vec::new();
	let fixed = [Some(String::from("root")), linux.then(|| String::from("ubuntu"))];
	for name in local
		.into_iter()
		.chain(users)
		.chain(fixed.into_iter().flatten())
	{
		if refused != Some(name.as_str()) && !names.contains(&name) {
			names.push(name);
		}
	}
	names.truncate(NAMES);
	names
}

/// The names to offer for `join`, asked again after `refused`.
fn names(app: &Tern, join: &Join, refused: Option<&str>) -> Vec<String> {
	let login = status(join.account).map_or_default(|status| status.login.clone());
	let users: Vec<String> = app
		.session
		.hosts()
		.iter()
		.filter_map(|host| host.address().parse::<HostSpec>().ok())
		.chain(app.tailnet.saved.iter().cloned())
		.filter_map(|spec| spec.user)
		.collect();
	offered_names(&login, users, join.machine.os.eq_ignore_ascii_case("linux"), refused)
}

// ------------------------------------------------------------ the screens

/// The step the flow shows now; `None` while it is closed.
pub fn screen(app: &Tern) -> Option<Screen> {
	let run = app.tailnet.run.as_ref()?;
	Some(match &run.step {
		Step::SignIn(sign) => sign_in_screen(app, sign),
		Step::Unavailable(why) => trouble(why, Does::SignIn),
		Step::Machines => machines_screen(app),
		Step::Join(join) => join_screen(app, join),
	})
}

/// A sign-in that cannot go on, `why`; `again` tries it again.
fn trouble(why: &str, again: Does) -> Screen {
	let mut screen = Screen::new(Kind::SignIn, tr!("tailnet.sign_in"), why);
	screen.bad = true;
	screen.buttons = vec![
		button(tr!("tailnet.retry"), again, true),
		button(tr!("tailnet.cancel"), Does::Close, false),
	];
	screen
}

/// The sign-in of the account `sign` follows.
fn sign_in_screen(app: &Tern, sign: &SignIn) -> Screen {
	let cancel = || button(tr!("tailnet.cancel"), Does::Close, false);
	let status = status(sign.account);
	match status.as_deref() {
		Some(status) if status.state == State::Approval => {
			let mut screen = Screen::new(
				Kind::Approval,
				tr!("tailnet.approval.title"),
				tr!("tailnet.approval.detail", tailnet = tailnet_of(status)),
			);
			screen.busy = true;
			screen.buttons = vec![button(tr!("tailnet.close"), Does::Close, false)];
			screen
		},
		Some(status) if status.url.is_some() => {
			let scan = scannable(app);
			let (detail, label) = if scan {
				(tr!("tailnet.signin.detail"), tr!("tailnet.signin.browser"))
			} else {
				(tr!("tailnet.signin.browse"), tr!("tailnet.browser"))
			};
			let mut screen = Screen::new(Kind::SignIn, tr!("tailnet.sign_in"), detail);
			screen.code = sign
				.code
				.as_ref()
				.filter(|_| scan)
				.map(|(_, code)| Arc::clone(code));
			screen.buttons = vec![button(label, Does::Browser, true), cancel()];
			screen
		},
		// A sign-in this flow began starts over; one signed in to before is
		// tried again, never doubled.
		Some(Status { error: Some(error), .. }) => trouble(
			error,
			if sign.fresh {
				Does::SignIn
			} else {
				Does::Retry
			},
		),
		_ => {
			let detail = if app.tailnet.slow {
				tr!("tailnet.wait.slow")
			} else {
				tr!("tailnet.wait.detail")
			};
			let mut screen = Screen::new(Kind::SignIn, tr!("tailnet.wait.title"), detail);
			screen.busy = true;
			screen.buttons = vec![cancel()];
			screen
		},
	}
}

/// The tailnets' computers.
fn machines_screen(app: &Tern) -> Screen {
	let accounts = nodes::accounts();
	let machines = nodes::machines(&accounts);
	*app.tailnet.drawn.borrow_mut() = machines
		.iter()
		.map(|machine| (machine.account, machine.node.id.clone()))
		.collect();
	let mut tailnets: Vec<&str> = Vec::new();
	let mut logins: Vec<&str> = Vec::new();
	for account in accounts
		.iter()
		.filter(|account| account.status.state == State::Running)
	{
		let (tailnet, login) = (tailnet_of(&account.status), account.status.login.as_str());
		if !tailnets.contains(&tailnet) {
			tailnets.push(tailnet);
		}
		if !logins.contains(&login) {
			logins.push(login);
		}
	}
	let (tailnets, logins) = (tailnets.join(", "), logins.join(", "));
	let mut screen = if machines.is_empty() {
		Screen::new(
			Kind::Machines,
			tr!("tailnet.machines.none"),
			tr!("tailnet.machines.empty", tailnet = tailnets.as_str(), login = logins.as_str()),
		)
	} else {
		Screen::new(Kind::Machines, tr!("tailnet.machines.title"), logins)
	};
	screen.rows = machines
		.iter()
		.map(|machine| {
			let node = &machine.node;
			let mut detail = if host_of(app, machine.account, node).is_some() {
				tr!("tailnet.connected").into_owned()
			} else if node.online {
				os_label(&node.os)
			} else {
				tr!("tailnet.offline", os = os_label(&node.os).as_str())
			};
			if let Some(who) = whose(&accounts, &machines, machine.account, node) {
				detail = tr!("tailnet.row.who", detail = detail.as_str(), who = who.as_str());
			}
			Row { icon: os_icon(&node.os), label: node.name.clone(), detail, dim: !node.online }
		})
		.collect();
	screen.buttons = vec![
		button(tr!("tailnet.paste"), Does::Link, false),
		button(tr!("tailnet.done"), Does::Close, false),
	];
	screen
}

/// Getting in to `join`'s computer.
fn join_screen(app: &Tern, join: &Join) -> Screen {
	let accounts = nodes::accounts();
	let who = whose(&accounts, &nodes::machines(&accounts), join.account, &join.machine);
	let name = called(&join.machine.name, who.as_deref());
	let name = name.as_str();
	let back = || button(tr!("tailnet.back"), Does::Back, false);
	match &join.view {
		View::Running { step, note } => {
			let mut screen = Screen::new(Kind::Joining, name, "");
			screen.steps = stages(*step, note);
			screen.busy = true;
			screen.buttons = vec![button(tr!("tailnet.cancel"), Does::Back, false)];
			screen
		},
		View::Account { refused, other } => {
			let title = tr!("tailnet.account.title", name = name);
			let mut screen = Screen::new(Kind::Account, title, "");
			if *other {
				screen.field =
					Some(Field { label: tr!("tailnet.account.field").into_owned(), secret: false });
				screen.buttons = vec![button(tr!("tailnet.login"), Does::Submit, true), back()];
			} else {
				screen.detail = match refused {
					Some(user) => tr!("tailnet.account.refused", user = user.as_str()),
					None => tr!("tailnet.account.hint").into_owned(),
				};
				screen.rows = names(app, join, refused.as_deref())
					.into_iter()
					.map(|label| Row { icon: Icon::User, label, detail: String::new(), dim: false })
					.collect();
				screen.buttons =
					vec![button(tr!("tailnet.account.another"), Does::Another, false), back()];
			}
			screen
		},
		View::Password { user, retry } => {
			let detail = if *retry {
				tr!("tailnet.password.retry").into_owned()
			} else {
				tr!("tailnet.password.detail", name = name)
			};
			let mut screen = Screen::new(
				Kind::Password,
				tr!("tailnet.password.title", user = user.as_str()),
				detail,
			);
			screen.bad = *retry;
			screen.field =
				Some(Field { label: tr!("tailnet.password.field").into_owned(), secret: true });
			screen.buttons = vec![button(tr!("tailnet.login"), Does::Submit, true), back()];
			screen
		},
		View::Prompt { text, echo } => {
			let mut screen =
				Screen::new(Kind::Password, tr!("tailnet.prompt.title", name = name), plain(text));
			screen.field =
				Some(Field { label: tr!("tailnet.prompt.field").into_owned(), secret: !echo });
			screen.buttons = vec![button(tr!("tailnet.continue"), Does::Submit, true), back()];
			screen
		},
		View::Confirm { code, .. } => {
			let scan = scannable(app);
			let (detail, label) = if scan {
				(tr!("tailnet.confirm.detail", name = name), tr!("tailnet.confirm.browser"))
			} else {
				(tr!("tailnet.confirm.browse", name = name), tr!("tailnet.browser"))
			};
			// The page is the computer's to ask for; what it offers instead
			// is not.
			let detail = format!("{detail} {}", tr!("tailnet.confirm.check", name = name));
			let mut screen = Screen::new(Kind::Confirm, tr!("tailnet.confirm.title"), detail);
			screen.code = code.clone().filter(|_| scan);
			screen.buttons = vec![button(label, Does::Browser, true), back()];
			screen
		},
		View::Failed(error) => {
			let mut screen =
				Screen::new(Kind::Failed, tr!("tailnet.failed.title", name = name), error.as_str());
			screen.bad = true;
			screen.buttons = vec![
				button(tr!("tailnet.retry"), Does::Retry, true),
				button(tr!("tailnet.paste"), Does::Link, false),
				back(),
			];
			screen
		},
	}
}

/// The flow in the app's state (`tailnet`): its step's words and what it
/// offers, never a link or what was typed.
pub fn state(app: &Tern) -> Json {
	let Some(screen) = screen(app) else {
		return json!({ "open": false, "signed_in": signed_in(app) });
	};
	json!({
		"open": true,
		"signed_in": signed_in(app),
		"kind": screen.kind.key(),
		"title": screen.title,
		"code": screen.code.is_some(),
		"rows": screen.rows.iter().map(|row| &row.label).collect::<Vec<_>>(),
		"steps": screen.steps.iter().map(|stage| json!([stage.label, stage.at.key()])).collect::<Vec<_>>(),
		"field": screen.field.as_ref().map(|field| json!({ "label": field.label, "secret": field.secret })),
		"busy": screen.busy,
		"bad": screen.bad,
		"buttons": screen.buttons.iter().map(|button| &button.label).collect::<Vec<_>>(),
	})
}

// ------------------------------------------------------------ the flow

/// Whether the flow shows.
pub const fn is_open(app: &Tern) -> bool {
	app.tailnet.run.is_some()
}

/// The computer being got in to; `None` unless a join is under way.
pub fn joining(app: &Tern) -> Option<Node> {
	match app.tailnet.run.as_ref().map(|run| &run.step) {
		Some(Step::Join(join)) => Some(join.machine.clone()),
		_ => None,
	}
}

/// Shows the flow where it stands: the computers when signed in, else the
/// sign-in under way, else a new one begins.
pub fn open(app: &mut Tern) {
	enter(app, None);
}

/// [`open`], where tailnet `id` stands: at the computers while it is up, else
/// at signing in to it.
pub fn open_at(app: &mut Tern, id: u32) {
	enter(app, Some(id));
}

/// Opens the flow at tailnet `id`, else at the first one that is up, else at
/// the first.
fn enter(app: &mut Tern, id: Option<u32>) {
	if app.tailnet.run.is_none() {
		read_saved(app);
		let accounts = nodes::accounts();
		let up = |account: &Account| account.status.state == State::Running;
		let account = accounts
			.iter()
			.find(|account| Some(account.id) == id)
			.or_else(|| accounts.iter().find(|account| up(account)))
			.or_else(|| accounts.first());
		let step = match account {
			Some(account) if up(account) => Step::Machines,
			Some(account) => Step::SignIn(SignIn::new(account.id, false)),
			None => begin(app),
		};
		app.tailnet.run = Some(Run { step });
		refresh(app);
	}
	settle(app);
}

/// Gives up what is under way and closes the flow.
pub fn close(app: &mut Tern) {
	abandon(app);
	settle(app);
}

/// A button pressed; `text` is what the step's field holds.
pub fn press(app: &mut Tern, does: Does, text: Option<String>) {
	if app.tailnet.run.is_none() && does != Does::SignIn {
		return;
	}
	touch::haptic(app, Haptic::Light);
	match does {
		Does::SignIn => {
			abandon(app);
			let step = begin(app);
			app.tailnet.run = Some(Run { step });
			refresh(app);
		},
		Does::Browser => browse(app),
		Does::Submit => submit(app, text.unwrap_or_default()),
		Does::Another => {
			if let Some(Step::Join(join)) = step_mut(app)
				&& let View::Account { other, .. } = &mut join.view
			{
				*other = true;
			}
		},
		Does::Retry => retry(app),
		Does::Link | Does::Close => abandon(app),
		Does::Back => back(app),
	}
	settle(app);
}

/// Row `row` picked, as it was drawn last.
pub fn pick(app: &mut Tern, row: usize) {
	let drawn = app.tailnet.drawn.borrow().get(row).cloned();
	pick_drawn(app, row, drawn.as_ref());
}

/// Row `row` picked where it was drawn as computer `drawn`, on a surface that
/// may be a moment behind the window.
pub fn pick_drawn(app: &mut Tern, row: usize, drawn: Option<&Drawn>) {
	if matches!(app.tailnet.run.as_ref().map(|run| &run.step), Some(Step::Machines)) {
		// The computer that was drawn there, not whatever is there now.
		let Some(machine) = drawn.and_then(computer) else {
			return;
		};
		touch::haptic(app, Haptic::Selection);
		match host_of(app, machine.account, &machine.node) {
			Some(address) => switch(app, &address),
			None => start_join(app, machine, None),
		}
	} else if let Some(name) = offers(app).into_iter().nth(row) {
		touch::haptic(app, Haptic::Selection);
		answer_user(app, name);
	} else {
		return;
	}
	settle(app);
}

/// The account names the join's question offers now.
fn offers(app: &Tern) -> Vec<String> {
	match app.tailnet.run.as_ref().map(|run| &run.step) {
		Some(Step::Join(join)) => match &join.view {
			View::Account { refused, other: false } => names(app, join, refused.as_deref()),
			_ => Vec::new(),
		},
		_ => Vec::new(),
	}
}

/// The app's phase turned to `phase`: back in front, the device's network
/// may have changed, and a sign-in the window waited out in the browser
/// shows its computers.
pub(in crate::view) fn phase(app: &mut Tern, phase: AppPhase) {
	app.tailnet.behind = phase != AppPhase::Active;
	if app.tailnet.behind {
		return;
	}
	nodes::front();
	refresh(app);
	settle(app);
}

/// The flow's step, to change.
fn step_mut(app: &mut Tern) -> Option<&mut Step> {
	app.tailnet.run.as_mut().map(|run| &mut run.step)
}

/// The sign-in the flow follows, to change.
fn sign_in_mut(app: &mut Tern) -> Option<&mut SignIn> {
	match step_mut(app) {
		Some(Step::SignIn(sign)) => Some(sign),
		_ => None,
	}
}

/// The step a new sign-in begins at.
fn begin(app: &Tern) -> Step {
	match nodes::sign_in(app.service_wake(Capability::Tailnet)) {
		Ok(account) => Step::SignIn(SignIn::new(account, true)),
		Err(why) => Step::Unavailable(why),
	}
}

/// Gives up what is under way and closes: a sign-in this flow began and
/// that never ran leaves nothing behind, a setup stops.
fn abandon(app: &mut Tern) {
	let Some(run) = app.tailnet.run.take() else {
		return;
	};
	match run.step {
		Step::SignIn(sign) if sign.fresh => {
			if !status(sign.account).is_some_and(|status| nodes::signed(&status)) {
				nodes::sign_out(sign.account);
			}
		},
		Step::Join(mut join) => stop(&mut join),
		_ => {},
	}
}

/// Stops `join`'s setup, a pending question answered with nothing first.
fn stop(join: &mut Join) {
	if let Some(setup) = join.setup.take() {
		if matches!(join.view, View::Account { .. } | View::Password { .. } | View::Prompt { .. }) {
			setup.answer(None);
		}
		drop(setup);
	}
}

/// Follows the nodes: a sign-in that ran shows the computers (when the
/// window is in front), a link that came gets its code.
fn refresh(app: &mut Tern) {
	let followed = match app.tailnet.run.as_ref().map(|run| &run.step) {
		Some(Step::SignIn(sign)) => Some(sign.account),
		Some(Step::Machines) if nodes::accounts().is_empty() => return abandon(app),
		_ => None,
	};
	let Some(account) = followed else {
		return;
	};
	let Some(status) = status(account) else {
		return abandon(app);
	};
	// A login that ran out has no link until one is asked for, once.
	if status.state == State::SignIn
		&& status.url.is_none()
		&& let Some(sign) = sign_in_mut(app)
		&& !sign.fresh
		&& !std::mem::replace(&mut sign.renewed, true)
	{
		nodes::renew(account);
	}
	if status.state == State::Running {
		// Behind the browser the computers wait until the window is back.
		if !app.tailnet.behind {
			read_saved(app);
			if let Some(run) = &mut app.tailnet.run {
				run.step = Step::Machines;
			}
			touch::haptic(app, Haptic::Success);
		}
	} else if let Some(url) = &status.url
		&& let Some(sign) = sign_in_mut(app)
		&& sign.code.as_ref().is_none_or(|(shown, _)| shown != url)
	{
		sign.code = Qr::encode(url)
			.inspect_err(|error| tracing::debug!(%error, "cannot draw the sign-in code"))
			.ok()
			.map(|code| (url.clone(), Arc::new(code)));
	}
}

/// Whether a sign-in waits for its link.
fn waiting(app: &Tern) -> bool {
	match app.tailnet.run.as_ref().map(|run| &run.step) {
		Some(Step::SignIn(sign)) => status(sign.account).is_some_and(|status| {
			status.state != State::Approval && status.url.is_none() && status.error.is_none()
		}),
		_ => false,
	}
}

/// Times the wait for a sign-in link: the timer runs while the step waits
/// and not a moment longer.
fn track(app: &mut Tern) {
	let waits = waiting(app);
	if waits {
		if app.tailnet.timer.is_none() && !app.tailnet.slow {
			let owner = app.stage.root();
			let timer = app.ui.after_for(owner, SLOW_MS, |doc| defer(doc, slow));
			app.tailnet.timer = Some((owner, timer));
		}
	} else {
		if let Some((owner, timer)) = app.tailnet.timer.take() {
			app.ui.cancel_timer_for(owner, timer);
		}
		app.tailnet.slow = false;
	}
}

/// The link took too long.
fn slow(app: &mut Tern) {
	app.tailnet.timer = None;
	if waiting(app) {
		app.tailnet.slow = true;
		settle(app);
	}
}

/// Hands the surfaces the step if it changed.
fn settle(app: &mut Tern) {
	track(app);
	let screen = screen(app);
	if screen == app.tailnet.shown {
		return;
	}
	app.tailnet.shown = screen;
	sheet::present(app);
	app.render();
}

/// Takes the news: the nodes' and the setup's.
fn poll(app: &mut Tern) {
	// The pages that list the tailnets, or lead to them, follow them whether
	// the flow is open or not.
	let listed = sheet::offered();
	if listed != app.tailnet.listed {
		app.tailnet.listed = listed;
		app.render();
	}
	let events = match step_mut(app) {
		Some(Step::Join(join)) => join.setup.as_ref().map_or_default(Setup::poll),
		Some(_) => Vec::new(),
		None => return,
	};
	apply(app, events);
	refresh(app);
	settle(app);
}

/// Opens the browser at the step's link.
fn browse(app: &mut Tern) {
	let url = match app.tailnet.run.as_ref().map(|run| &run.step) {
		Some(Step::SignIn(sign)) => status(sign.account).and_then(|status| status.url.clone()),
		Some(Step::Join(join)) => match &join.view {
			View::Confirm { url, .. } => Some(url.clone()),
			_ => None,
		},
		_ => None,
	};
	if let Some(url) = url {
		app.system.open_url(url);
	}
}

/// Answers the question the step asks with `text`.
fn submit(app: &mut Tern, text: String) {
	let Some(Step::Join(join)) = step_mut(app) else {
		return;
	};
	let naming = matches!(join.view, View::Account { other: true, .. });
	let asking = matches!(join.view, View::Password { .. } | View::Prompt { .. });
	if naming {
		let name = text.trim().to_owned();
		if !name.is_empty() {
			answer_user(app, name);
		}
	} else if asking && !text.is_empty() {
		// The text goes to the setup and nowhere else.
		if let Some(setup) = &join.setup {
			setup.answer(Some(text));
		}
		join.view = View::Running { step: Some(SetupStep::Login), note: String::new() };
	}
}

/// Answers the account question with `name`, which is kept for another go.
fn answer_user(app: &mut Tern, name: String) {
	let Some(Step::Join(join)) = step_mut(app) else {
		return;
	};
	if let Some(setup) = &join.setup {
		setup.answer(Some(name.clone()));
	}
	join.user = Some(name);
	join.view = View::Running { step: Some(SetupStep::Login), note: String::new() };
}

/// Gives up getting in and shows the computers.
fn back(app: &mut Tern) {
	if let Some(Step::Join(join)) = step_mut(app) {
		stop(join);
		if let Some(run) = &mut app.tailnet.run {
			run.step = Step::Machines;
		}
	}
}

/// Gets in again, from the start, as the account last tried; a sign-in of a
/// tailnet signed in to before is tried again.
fn retry(app: &mut Tern) {
	let again = match step_mut(app) {
		Some(Step::SignIn(sign)) if !sign.fresh => {
			sign.renewed = true;
			Some(sign.account)
		},
		_ => None,
	};
	if let Some(account) = again {
		return nodes::retry(account, app.service_wake(Capability::Tailnet));
	}
	let Some(Step::Join(join)) = step_mut(app) else {
		return;
	};
	if !matches!(join.view, View::Failed(_)) {
		return;
	}
	let machine = Machine { account: join.account, node: join.machine.clone() };
	let user = join.user.take();
	stop(join);
	start_join(app, machine, user);
}

/// Switches to the host at `address`, which the window or this machine has
/// already, and closes the flow.
fn switch(app: &mut Tern, address: &str) {
	match app.session.add_host(address) {
		Ok(_) => {
			touch::haptic(app, Haptic::Success);
			abandon(app);
		},
		Err(error) => {
			touch::haptic(app, Haptic::Error);
			stencil_kit::toast_level(
				&mut app.ui,
				stencil_kit::ToastLevel::Error,
				&tr!("phone.hosts.could_not_connect"),
				&error,
			);
		},
	}
}

/// Starts getting in to `machine` as `user`, or as the computer asks.
fn start_join(app: &mut Tern, machine: Machine, user: Option<String>) {
	let (setup, view) = match launch(app, &machine, user.clone()) {
		Ok(setup) => (setup, View::running()),
		Err(error) => (None, View::Failed(error)),
	};
	let join = Join { account: machine.account, machine: machine.node, user, setup, view };
	if let Some(run) = &mut app.tailnet.run {
		run.step = Step::Join(Box::new(join));
	}
}

/// The setup that gets in to `machine`; none when a scenario staged the
/// tailnet.
fn launch(app: &Tern, machine: &Machine, user: Option<String>) -> Result<Option<Setup>, String> {
	if nodes::is_staged() {
		return Ok(None);
	}
	let tailnet =
		nodes::node(machine.account).ok_or_else(|| tr!("tailnet.unavailable").into_owned())?;
	let known_hosts = crate::daemon::remote::known_hosts_path().ok_or_else(|| {
		tr!("blocks.hosts.tern_has_no_config_directory_to_pin_the_host").into_owned()
	})?;
	let over = Over { tailnet, peer: machine.node.clone(), user };
	let options = SetupOptions { interactive: false, known_hosts };
	Setup::over(over, options, app.service_wake(Capability::Tailnet))
		.map(Some)
		.map_err(|error| error.to_string())
}

/// Applies what the setup reported, in order.
fn apply(app: &mut Tern, events: Vec<SetupEvent>) {
	for event in events {
		let Some(Step::Join(join)) = step_mut(app) else {
			return;
		};
		match event {
			SetupEvent::Step(step) => {
				join.view = View::Running { step: Some(step), note: String::new() }
			},
			SetupEvent::Note(note) => {
				let step = match &join.view {
					View::Running { step, .. } => *step,
					_ => None,
				};
				join.view = View::Running { step, note };
			},
			SetupEvent::Ask(SetupAsk::User { refused }) => {
				join.view = View::Account { refused, other: false };
				touch::haptic(app, Haptic::Light);
			},
			SetupEvent::Ask(SetupAsk::Password { user, retry }) => {
				join.user = Some(user.clone());
				join.view = View::Password { user, retry };
				touch::haptic(app, Haptic::Light);
			},
			SetupEvent::Ask(SetupAsk::Prompt { text, echo }) => {
				join.view = View::Prompt { text, echo };
				touch::haptic(app, Haptic::Light);
			},
			SetupEvent::Ask(SetupAsk::Browse { url }) => {
				let code = Qr::encode(&url)
					.inspect_err(|error| tracing::debug!(%error, "cannot draw the confirmation code"))
					.ok()
					.map(Arc::new);
				join.view = View::Confirm { url, code };
				touch::haptic(app, Haptic::Light);
			},
			SetupEvent::Failed { error, .. } => {
				join.setup = None;
				join.view = View::Failed(error);
				touch::haptic(app, Haptic::Error);
			},
			SetupEvent::Done(done) => return finish(app, done),
		}
	}
}

/// The computer is set up: the window adds it as a host under its name,
/// and the flow closes.
fn finish(app: &mut Tern, done: SetupDone) {
	let Some(Step::Join(join)) = step_mut(app) else {
		return;
	};
	let name = if done.name.trim().is_empty() {
		join.machine.name.clone()
	} else {
		done.name
	};
	let offered = Offered { from: LOCAL, address: done.spec.to_string(), name };
	match app.session.add_shared_host(&offered) {
		Ok(_) => {
			touch::haptic(app, Haptic::Success);
			abandon(app);
		},
		Err(error) => {
			if let Some(Step::Join(join)) = step_mut(app) {
				join.setup = None;
				join.view = View::Failed(error);
			}
			touch::haptic(app, Haptic::Error);
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{session::Session, settings::Settings};

	/// A window with no nodes: only what a scenario stages.
	fn window() -> Tern {
		crate::i18n::init();
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		app.ui.set_viewport(900.0, 600.0, 1.0);
		Script::Off.run(&mut app).expect("staged");
		app
	}

	/// `ms` go by, and what the timers asked for runs.
	fn wait(app: &mut Tern, ms: f64) {
		let now = app.ui.now + ms;
		app.ui.update(now);
		app.ui.run_callbacks();
		app.drain_deferred();
	}

	/// Stages the account `status` describes, not begun by the flow, and
	/// opens the flow on it.
	fn resume(app: &mut Tern, status: Status) {
		nodes::stage(vec![nodes::Account { id: 1, status: Arc::new(status) }]);
		open(app);
	}

	/// The step now shown.
	fn shown(app: &Tern) -> Screen {
		screen(app).expect("the flow is open")
	}

	/// Stages a tailnet of `me@example.com` with two computers and opens
	/// its computers.
	fn machines(app: &mut Tern) {
		Script::On(String::from("me@example.com"), String::from("example.ts.net"))
			.run(app)
			.expect("staged");
		Script::Machine(
			String::from("spark"),
			String::from("linux"),
			String::from("192.0.2.1"),
			false,
		)
		.run(app)
		.expect("staged");
		Script::Machine(
			String::from("studio"),
			String::from("macOS"),
			String::from("192.0.2.2"),
			true,
		)
		.run(app)
		.expect("staged");
	}

	#[test]
	fn a_sign_in_walks_to_the_computers_and_into_one() {
		let mut app = window();
		Script::SignIn(None).run(&mut app).expect("staged");
		let wait = shown(&app);
		assert_eq!((wait.kind, wait.busy), (Kind::SignIn, true));
		assert_eq!(wait.buttons.iter().map(|b| b.does).collect::<Vec<_>>(), [Does::Close]);

		Script::SignIn(Some(String::from("https://login.example.com/a/1234")))
			.run(&mut app)
			.expect("staged");
		let link = shown(&app);
		assert!(link.code.is_some());
		assert_eq!(
			link
				.buttons
				.iter()
				.map(|b| (b.does, b.lead))
				.collect::<Vec<_>>(),
			[(Does::Browser, true), (Does::Close, false)]
		);

		Script::Approval(String::from("example.ts.net"))
			.run(&mut app)
			.expect("staged");
		assert_eq!(shown(&app).kind, Kind::Approval);

		machines(&mut app);
		let list = shown(&app);
		assert_eq!(list.kind, Kind::Machines);
		assert_eq!(list.detail, "me@example.com");
		let rows: Vec<_> = list
			.rows
			.iter()
			.map(|r| (r.label.as_str(), r.detail.as_str(), r.dim))
			.collect();
		assert_eq!(rows, [("spark", "Linux", false), ("studio", "macOS · offline", true)]);

		pick(&mut app, 0);
		let joining = shown(&app);
		assert_eq!(
			(joining.kind, joining.title.as_str(), joining.busy),
			(Kind::Joining, "spark", true)
		);
		assert_eq!(joining.buttons.iter().map(|b| b.does).collect::<Vec<_>>(), [Does::Back]);

		let running = shown(&app);
		assert_eq!(running.detail, "");
		assert_eq!(running.steps.iter().map(|s| s.at).collect::<Vec<_>>(), [
			At::Now,
			At::Next,
			At::Next,
			At::Next,
			At::Next
		]);
		Script::Step(SetupStep::Install, Some(String::from("Downloading Tern 1.0.2 on spark…")))
			.run(&mut app)
			.expect("staged");
		let installing = shown(&app);
		assert_eq!(
			installing
				.steps
				.iter()
				.map(|s| (s.at, s.note.as_str()))
				.collect::<Vec<_>>(),
			[
				(At::Done, ""),
				(At::Done, ""),
				(At::Now, "Downloading Tern 1.0.2 on spark…"),
				(At::Next, ""),
				(At::Next, ""),
			]
		);
		Script::Step(SetupStep::Login, None)
			.run(&mut app)
			.expect("staged");

		Script::AskUser(None).run(&mut app).expect("staged");
		let account = shown(&app);
		assert_eq!(account.kind, Kind::Account);
		let names: Vec<_> = account.rows.iter().map(|r| r.label.as_str()).collect();
		assert_eq!(names, ["me", "root", "ubuntu"]);

		press(&mut app, Does::Another, None);
		assert_eq!(shown(&app).field.map(|f| f.secret), Some(false));
		press(&mut app, Does::Submit, Some(String::from("  julian ")));
		assert_eq!(shown(&app).kind, Kind::Joining);

		Script::AskUser(Some(String::from("julian")))
			.run(&mut app)
			.expect("staged");
		let refused = shown(&app);
		assert!(refused.detail.contains("julian"), "{}", refused.detail);
		pick(&mut app, 0);
		assert_eq!(shown(&app).kind, Kind::Joining);

		Script::AskPassword(String::from("me"), false)
			.run(&mut app)
			.expect("staged");
		let password = shown(&app);
		assert_eq!((password.kind, password.field.map(|f| f.secret)), (Kind::Password, Some(true)));
		press(&mut app, Does::Submit, Some(String::new()));
		assert_eq!(shown(&app).kind, Kind::Password, "an empty password is no answer");
		press(&mut app, Does::Submit, Some(String::from("hunter2")));
		assert_eq!(shown(&app).kind, Kind::Joining);
		Script::AskPassword(String::from("me"), true)
			.run(&mut app)
			.expect("staged");
		let again = shown(&app);
		assert!(again.bad && !again.detail.is_empty());

		Script::Failed(String::from("spark refused the login."))
			.run(&mut app)
			.expect("staged");
		let failed = shown(&app);
		assert_eq!((failed.kind, failed.bad), (Kind::Failed, true));
		assert_eq!(failed.buttons.iter().map(|b| b.does).collect::<Vec<_>>(), [
			Does::Retry,
			Does::Link,
			Does::Back
		]);

		press(&mut app, Does::Retry, None);
		assert_eq!(shown(&app).kind, Kind::Joining);
		Script::Done.run(&mut app).expect("staged");
		assert!(!is_open(&app), "a finished join closes the flow");
		assert!(
			app.session
				.hosts()
				.iter()
				.any(|host| host.address().ends_with("@192.0.2.1")),
			"the computer is a host of the window"
		);
	}

	#[test]
	fn back_and_close_leave_no_join_behind() {
		let steps: [fn(&mut Tern); 6] = [
			|app| {
				Script::Join(String::from("spark"))
					.run(app)
					.expect("staged")
			},
			|app| Script::AskUser(None).run(app).expect("staged"),
			|app| {
				Script::AskPassword(String::from("me"), false)
					.run(app)
					.expect("staged")
			},
			|app| {
				Script::AskPrompt(String::from("Verification code:"))
					.run(app)
					.expect("staged")
			},
			|app| {
				Script::AskBrowse(String::from("https://login.example.com/c/9"))
					.run(app)
					.expect("staged")
			},
			|app| {
				Script::Failed(String::from("No route."))
					.run(app)
					.expect("staged")
			},
		];
		for step in steps {
			let mut app = window();
			machines(&mut app);
			Script::Join(String::from("spark"))
				.run(&mut app)
				.expect("staged");
			step(&mut app);
			press(&mut app, Does::Back, None);
			assert_eq!(shown(&app).kind, Kind::Machines);
			assert!(!matches!(app.tailnet.run.as_ref().map(|r| &r.step), Some(Step::Join(_))));

			Script::Join(String::from("spark"))
				.run(&mut app)
				.expect("staged");
			step(&mut app);
			press(&mut app, Does::Close, None);
			assert!(!is_open(&app));
			assert!(screen(&app).is_none());
		}
	}

	#[test]
	fn a_sign_in_given_up_leaves_no_account() {
		let mut app = window();
		open(&mut app);
		assert_eq!(nodes::accounts().len(), 1);
		assert_eq!(shown(&app).kind, Kind::SignIn);
		press(&mut app, Does::Close, None);
		assert!(!is_open(&app));
		assert!(nodes::accounts().is_empty());
	}

	#[test]
	fn a_word_with_nothing_to_act_on_fails_the_scenario() {
		let mut app = window();
		assert!(
			Script::Machine("a".into(), "linux".into(), "192.0.2.9".into(), false)
				.run(&mut app)
				.is_err()
		);
		Script::SignIn(None).run(&mut app).expect("staged");
		assert!(Script::Join(String::from("spark")).run(&mut app).is_err());
		assert!(Script::AskUser(None).run(&mut app).is_err());
		assert!(Script::Done.run(&mut app).is_err());
		assert!(
			Script::Machine("a".into(), "linux".into(), "not an address".into(), false)
				.run(&mut app)
				.is_err()
		);
		assert_eq!(shown(&app).kind, Kind::SignIn, "a failed word changes nothing");
	}

	#[test]
	fn an_account_waiting_for_approval_is_kept_when_the_flow_closes() {
		let mut app = window();
		Script::Approval(String::from("example.ts.net"))
			.run(&mut app)
			.expect("staged");
		let waiting = shown(&app);
		assert_eq!((waiting.kind, waiting.busy), (Kind::Approval, true));
		assert_eq!(
			waiting
				.buttons
				.iter()
				.map(|b| (b.label.as_str(), b.does))
				.collect::<Vec<_>>(),
			[("Close", Does::Close)]
		);
		press(&mut app, Does::Close, None);
		assert!(!is_open(&app));
		assert_eq!(nodes::accounts().len(), 1, "the login is not thrown away");
		open(&mut app);
		assert_eq!(shown(&app).kind, Kind::Approval);
	}

	#[test]
	fn a_login_that_ran_out_asks_for_a_link_once_and_is_left_alone() {
		let mut app = window();
		resume(&mut app, Status { state: State::SignIn, ..Status::default() });
		assert_eq!(shown(&app).kind, Kind::SignIn);
		let renewed = |app: &Tern| {
			matches!(
				app.tailnet.run.as_ref().map(|run| &run.step),
				Some(Step::SignIn(sign)) if sign.renewed
			)
		};
		assert!(renewed(&app), "a new link is asked for as the flow comes to it");
		press(&mut app, Does::Close, None);
		assert_eq!(nodes::accounts().len(), 1, "giving up leaves the account alone");

		Script::SignIn(None).run(&mut app).expect("staged");
		assert!(!renewed(&app), "a sign-in the flow began asks for nothing more");
	}

	#[test]
	fn a_sign_in_that_gets_no_answer_says_so_until_the_link_comes() {
		let mut app = window();
		Script::SignIn(None).run(&mut app).expect("staged");
		let asking = shown(&app).detail;
		wait(&mut app, 9_000.0);
		assert_eq!(shown(&app).detail, asking);
		wait(&mut app, 1_500.0);
		let slow = shown(&app);
		assert_ne!(slow.detail, asking);
		assert_eq!(
			(slow.busy, slow.buttons.iter().map(|b| b.does).collect::<Vec<_>>()),
			(true, vec![Does::Close])
		);

		Script::SignIn(Some(String::from("https://login.example.com/a/1234")))
			.run(&mut app)
			.expect("staged");
		let link = shown(&app);
		assert!(link.code.is_some() && !link.busy);
		assert!(app.tailnet.timer.is_none() && !app.tailnet.slow);
	}

	#[test]
	fn the_slow_timer_ends_with_the_step() {
		let mut app = window();
		Script::SignIn(None).run(&mut app).expect("staged");
		assert!(app.tailnet.timer.is_some());
		press(&mut app, Does::Close, None);
		assert!(app.tailnet.timer.is_none());
		wait(&mut app, 12_000.0);
		assert!(!app.tailnet.slow, "a closed flow hears nothing of it");

		Script::SignIn(None).run(&mut app).expect("staged");
		Script::Approval(String::from("example.ts.net"))
			.run(&mut app)
			.expect("staged");
		assert!(app.tailnet.timer.is_none(), "an approval is not a missing link");
	}

	#[test]
	fn a_phone_signs_in_in_its_browser_and_a_wide_screen_shows_a_code() {
		let mut app = window();
		let url = String::from("https://login.example.com/a/1234");
		Script::SignIn(Some(url.clone()))
			.run(&mut app)
			.expect("staged");
		let wide = shown(&app);
		assert!(wide.code.is_some());
		assert_eq!(wide.buttons[0].does, Does::Browser, "it can sign in here all the same");

		app.ui.set_viewport(400.0, 800.0, 1.0);
		let narrow = shown(&app);
		assert!(narrow.code.is_none());
		assert_ne!(narrow.detail, wide.detail, "there is nothing to scan");
		assert_eq!(narrow.buttons[0].does, Does::Browser);

		machines(&mut app);
		Script::Join(String::from("spark"))
			.run(&mut app)
			.expect("staged");
		Script::AskBrowse(url).run(&mut app).expect("staged");
		let confirm = shown(&app);
		assert_eq!(confirm.kind, Kind::Confirm);
		assert!(confirm.code.is_none());
		assert!(confirm.detail.contains("spark"), "{}", confirm.detail);
		assert_eq!(confirm.buttons[0].does, Does::Browser);
	}

	/// A computer of a tailnet, owned by `login`.
	fn computer(name: &str, ip: [u8; 4], login: &str) -> Node {
		Node {
			name:   name.to_owned(),
			dns:    format!("{name}.example.ts.net"),
			ip:     Some(ip.into()),
			os:     String::from("linux"),
			online: true,
			login:  login.to_owned(),
			tags:   Vec::new(),
			ips:    vec![ip.into()],
			ssh:    Vec::new(),
			id:     format!("{ip:?}"),
		}
	}

	/// Two tailnets, each with a computer called `spark`: `192.0.2.1` on the
	/// first, `192.0.2.5` on the second.
	fn twins(app: &mut Tern) {
		Script::On(String::from("me@example.com"), String::from("a.ts.net"))
			.run(app)
			.expect("staged");
		Script::Machine(
			String::from("spark"),
			String::from("linux"),
			String::from("192.0.2.1"),
			false,
		)
		.run(app)
		.expect("staged");
		Script::Add(String::from("you@work.example"), String::from("b.ts.net"), None)
			.run(app)
			.expect("staged");
		Script::Machine(
			String::from("spark"),
			String::from("linux"),
			String::from("192.0.2.5"),
			false,
		)
		.run(app)
		.expect("staged");
	}

	#[test]
	fn computers_with_one_name_are_told_apart_and_picked_as_drawn() {
		let mut app = window();
		twins(&mut app);
		let rows = shown(&app).rows;
		assert_eq!(rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(), ["spark", "spark"]);
		assert_ne!(rows[0].detail, rows[1].detail, "the rows say which is which");
		assert!(rows[0].detail.contains("a.ts.net") && rows[1].detail.contains("b.ts.net"));

		// A computer that sorts first appears after the list was drawn.
		let mut accounts = nodes::accounts();
		let mut status = (*accounts[1].status).clone();
		status
			.peers
			.push(computer("alpha", [192, 0, 2, 9], "you@work.example"));
		accounts[1].status = Arc::new(status);
		nodes::stage(accounts);
		pick(&mut app, 1);
		let joined = joining(&app).expect("a join under way");
		assert_eq!(joined.ip, Some([192, 0, 2, 5].into()), "the second spark, as drawn");
		let title = shown(&app).title;
		assert!(title.contains("b.ts.net"), "the steps that follow say which: {title}");
	}

	#[test]
	fn a_computer_that_vanished_since_it_was_drawn_picks_nothing() {
		let mut app = window();
		twins(&mut app);
		shown(&app);
		let mut accounts = nodes::accounts();
		accounts[0].status = Arc::new(Status { peers: Vec::new(), ..(*accounts[0].status).clone() });
		nodes::stage(accounts);
		pick(&mut app, 0);
		assert!(joining(&app).is_none(), "not the other one that is at row 0 now");
		assert_eq!(shown(&app).kind, Kind::Machines);
	}

	#[test]
	fn another_members_computer_says_whose_it_is() {
		let account = |id, login: &str| Account {
			id,
			status: Arc::new(Status {
				state: State::Running,
				login: login.to_owned(),
				..Status::default()
			}),
		};
		let accounts = [account(1, "me@example.com")];
		let mine =
			Machine { account: 1, node: computer("spark", [192, 0, 2, 1], "me@example.com") };
		let theirs =
			Machine { account: 1, node: computer("studio", [192, 0, 2, 2], "kim@example.com") };
		let machines = [mine.clone(), theirs.clone()];
		assert_eq!(whose(&accounts, &machines, 1, &mine.node), None);
		assert_eq!(whose(&accounts, &machines, 1, &theirs.node).as_deref(), Some("kim@example.com"));

		// Two of hers with one name are told apart too.
		let mut other = theirs.clone();
		other.node.dns = String::from("studio.b.ts.net");
		let machines = [theirs.clone(), other.clone()];
		let says = |machine: &Machine| whose(&accounts, &machines, 1, &machine.node);
		assert_ne!(says(&theirs), says(&other));

		// A tagged one is nobody's.
		let ci = computer("ci", [192, 0, 2, 3], "tagged-devices");
		assert_eq!(whose(&accounts, &machines, 1, &ci), None);
	}

	#[test]
	fn a_host_is_a_computer_by_address_or_full_name_only() {
		let saved = |app: &mut Tern, address: &str| {
			app.tailnet.saved = vec![address.parse().expect("a host spec")];
		};
		let mut app = window();
		machines(&mut app);
		let spark = computer("spark", [192, 0, 2, 1], "me@example.com");
		saved(&mut app, "me@spark");
		assert!(host_of(&app, 1, &spark).is_none(), "the bare name is nobody's address");
		saved(&mut app, "me@spark.example.ts.net");
		assert!(host_of(&app, 1, &spark).is_some(), "its full name is");
		saved(&mut app, "me@192.0.2.1");
		assert!(host_of(&app, 1, &spark).is_some(), "so is its address");

		// The second tailnet gives out 192.0.2.5 too.
		let mut app = window();
		twins(&mut app);
		let lathe = computer("lathe", [192, 0, 2, 5], "me@example.com");
		saved(&mut app, "me@192.0.2.5");
		assert!(host_of(&app, 1, &lathe).is_none(), "another open tailnet has that address");
		assert!(host_of(&app, 2, &lathe).is_some(), "while for its own tailnet it is the host");
	}

	#[test]
	fn trying_a_saved_account_again_makes_no_second_one() {
		let mut app = window();
		let failed = Status { error: Some(String::from("no control server")), ..Status::default() };
		resume(&mut app, failed.clone());
		let screen = shown(&app);
		assert!(screen.bad);
		assert_eq!(screen.buttons[0].does, Does::Retry);
		press(&mut app, Does::Retry, None);
		assert_eq!(nodes::accounts().len(), 1);
		assert_eq!(shown(&app).kind, Kind::SignIn);

		// One this flow began starts over in place of itself.
		Script::SignIn(None).run(&mut app).expect("staged");
		nodes::stage(vec![Account { id: 1, status: Arc::new(failed) }]);
		assert_eq!(shown(&app).buttons[0].does, Does::SignIn);
	}

	#[test]
	fn a_question_the_computer_asks_is_one_plain_line_under_our_words() {
		let mut app = window();
		machines(&mut app);
		Script::Join(String::from("spark"))
			.run(&mut app)
			.expect("staged");
		let hostile = format!("Verification\ncode:\u{202e}\u{7}{}", "x".repeat(400));
		Script::AskPrompt(hostile).run(&mut app).expect("staged");
		let asked = shown(&app);
		assert_eq!(asked.title, "spark asks");
		assert_eq!(asked.detail.chars().count(), 200);
		assert!(asked.detail.starts_with("Verification code:x"));
		assert!(
			!asked
				.detail
				.chars()
				.any(|c| c.is_control() || c == '\u{202e}')
		);
	}

	#[test]
	fn confirming_says_what_the_page_has_to_be() {
		let mut app = window();
		machines(&mut app);
		Script::Join(String::from("spark"))
			.run(&mut app)
			.expect("staged");
		Script::AskBrowse(String::from("https://login.example.com/c/9"))
			.run(&mut app)
			.expect("staged");
		let check = tr!("tailnet.confirm.check", name = "spark");
		assert!(shown(&app).detail.contains(&check));
		app.ui.set_viewport(400.0, 800.0, 1.0);
		assert!(shown(&app).detail.contains(&check), "on a phone too");
	}

	#[test]
	fn what_a_scenario_staged_ends_with_its_window() {
		let mut app = window();
		machines(&mut app);
		assert!(nodes::is_staged());
		drop(app);
		assert!(!nodes::is_staged());
	}

	#[test]
	fn a_computer_the_window_has_is_switched_to_not_joined() {
		let mut app = window();
		machines(&mut app);
		let id = app.session.add_host("me@192.0.2.1").expect("a host");
		assert_eq!(shown(&app).rows[0].detail, "Connected");
		pick(&mut app, 0);
		assert!(!is_open(&app));
		assert_eq!(app.session.hosts().iter().filter(|h| h.id == id).count(), 1);
	}

	#[test]
	fn offered_names_are_the_login_then_hosts_users_then_the_usual() {
		let users = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
		assert_eq!(
			offered_names("Me@example.com", users(&["julian", "me", "deploy"]), true, None),
			["me", "julian", "deploy", "root", "ubuntu"]
		);
		assert_eq!(offered_names("me@example.com", users(&["a", "b", "c", "d"]), false, None), [
			"me", "a", "b", "c", "d"
		]);
		assert_eq!(offered_names("me@example.com", users(&["julian"]), false, Some("julian")), [
			"me", "root"
		]);
		assert_eq!(offered_names("not a name@x", users(&[]), false, None), ["root"]);
	}
}
