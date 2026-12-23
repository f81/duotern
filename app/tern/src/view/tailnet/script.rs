//! The flow's world commands (`tailnet …`): any step staged headless, driving
//! the same [`Flow`](super::Flow) a surface draws, over accounts and
//! computers that no node backs ([`crate::tailnet::stage`]).
//!
//! `sign-in`, `approval`, `on` and `join` open the flow at their step; the
//! words that follow (`machine`, `step`, `ask …`, `failed`, `done`) change
//! what is staged or feed the join what its setup would report; one that
//! has nothing to act on fails the scenario, saying what to stage first.

use std::sync::Arc;

use stencil_harness::CommandError;
use stencil_i18n::tr;
use stencil_net::tailscale::Node;
use stencil_tailnet::{State, Status};
use stencil_window::grammar::Grammar;

use super::{Run, SetupAsk, SetupDone, SetupEvent, SetupStep, SignIn, Step, Tern};
use crate::{
	daemon::remote::{DEFAULT_PORT, HostSpec},
	tailnet::{self as nodes, Account},
};

/// Where an account added with `tailnet add` stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Shape {
	/// Signed in and running.
	#[op("running")]
	Running,
	/// Waiting for an admin to approve this device.
	#[op("approval")]
	Approval,
	/// Its login ran out: it asks to sign in again.
	#[op("renew")]
	Renew,
	/// Starting: not up yet.
	#[op("connecting")]
	Connecting,
}

impl Shape {
	/// The node state it stands for.
	const fn state(self) -> State {
		match self {
			Self::Running => State::Running,
			Self::Approval => State::Approval,
			Self::Renew => State::SignIn,
			Self::Connecting => State::Starting,
		}
	}
}

/// The flow's world commands.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Leaves the tailnets staged and closes the flow: no account.
	#[op("tailnet off")]
	Off,
	/// Opens the flow at a sign-in, with the link to sign in at (none yet:
	/// "One moment").
	#[op("tailnet sign-in [{url}]")]
	SignIn(Option<String>),
	/// Opens the flow at a sign-in waiting for an admin of `tailnet`.
	#[op("tailnet approval {tailnet}")]
	Approval(String),
	/// Opens the flow at the computers of `tailnet`, signed in as `login`.
	#[op("tailnet on {login} {tailnet}")]
	On(String, String),
	/// Adds another account to the staged ones, without opening the flow or
	/// changing it: `state` is `running` (the default), `approval`, `renew`
	/// or `connecting`; a login of `-` is not known. The computers added
	/// next go to it.
	#[op("tailnet add {login} {tailnet} [{state}]")]
	Add(String, String, Option<Shape>),
	/// Adds a computer to the staged tailnet: its system (`linux`,
	/// `macOS`, `windows`) and tailnet address; `offline`: it is off.
	#[op("tailnet machine {name} {os} {ip} [offline]")]
	Machine(String, String, String, bool),
	/// Picks the computer `name`: getting in to it begins.
	#[op("tailnet join {name}")]
	Join(String),
	/// The setup reports a step, with its note.
	#[op("tailnet step {step} [{note}]")]
	Step(SetupStep, Option<String>),
	/// The setup asks which account to log in as; `refused`: the one the
	/// computer did not take.
	#[op("tailnet ask user [{refused}]")]
	AskUser(Option<String>),
	/// The setup asks for `user`'s password; `retry`: the last did not
	/// work.
	#[op("tailnet ask password {user} [retry]")]
	AskPassword(String, bool),
	/// The setup asks the computer's own question.
	#[op("tailnet ask prompt {text...}")]
	AskPrompt(String),
	/// The setup waits for the user to confirm at `url`.
	#[op("tailnet ask browse {url}")]
	AskBrowse(String),
	/// The setup failed, why.
	#[op("tailnet failed {text...}")]
	Failed(String),
	/// The setup is done: the computer is added.
	#[op("tailnet done")]
	Done,
	/// Shows the flow where it stands.
	#[op("tailnet open")]
	Open,
	/// Closes the flow.
	#[op("tailnet close")]
	Close,
}

impl Script {
	/// Runs it.
	///
	/// # Errors
	/// When a word has nothing to act on: a computer no account has, an
	/// account none is staged for, a join not under way, an address that
	/// is none.
	pub fn run(&self, app: &mut Tern) -> Result<(), CommandError> {
		match self {
			Self::Off => {
				super::abandon(app);
				nodes::stage(Vec::new());
			},
			Self::SignIn(url) => {
				let status = Status { url: url.clone(), ..Status::default() };
				show(app, status, |id| Step::SignIn(SignIn::new(id, true)));
			},
			Self::Approval(tailnet) => {
				let status =
					Status { state: State::Approval, tailnet: tailnet.clone(), ..Status::default() };
				show(app, status, |id| Step::SignIn(SignIn::new(id, true)));
			},
			Self::On(login, tailnet) => {
				let status = Status {
					state: State::Running,
					login: login.clone(),
					tailnet: tailnet.clone(),
					..Status::default()
				};
				show(app, status, |_| Step::Machines);
			},
			Self::Add(login, tailnet, shape) => add(login, tailnet, shape.unwrap_or(Shape::Running)),
			Self::Machine(name, os, ip, offline) => machine(name, os, ip, *offline)?,
			Self::Join(name) => join(app, name)?,
			Self::Step(step, note) => {
				let mut events = vec![SetupEvent::Step(*step)];
				events.extend(note.iter().cloned().map(SetupEvent::Note));
				feed(app, events)?;
			},
			Self::AskUser(refused) => ask(app, SetupAsk::User { refused: refused.clone() })?,
			Self::AskPassword(user, retry) => {
				ask(app, SetupAsk::Password { user: user.clone(), retry: *retry })?;
			},
			Self::AskPrompt(text) => ask(app, SetupAsk::Prompt { text: text.clone(), echo: true })?,
			Self::AskBrowse(url) => ask(app, SetupAsk::Browse { url: url.clone() })?,
			Self::Failed(error) => feed(app, vec![SetupEvent::Failed {
				step:           SetupStep::Login,
				error:          error.clone(),
				needs_terminal: false,
			}])?,
			Self::Done => done(app)?,
			Self::Open => super::open(app),
			Self::Close => super::abandon(app),
		}
		super::refresh(app);
		super::settle(app);
		Ok(())
	}
}

/// Feeds the join under way what its setup would report.
fn feed(app: &mut Tern, events: Vec<SetupEvent>) -> Result<(), CommandError> {
	if super::joining(app).is_none() {
		return Err(CommandError::Failed(tr!("tailnet.script.no_join").into_owned()));
	}
	super::apply(app, events);
	Ok(())
}

/// Stages the one account `status` describes and shows `step` for it.
fn show(app: &mut Tern, status: Status, step: impl FnOnce(u32) -> Step) {
	super::abandon(app);
	nodes::stage(vec![Account { id: 1, status: Arc::new(status) }]);
	super::read_saved(app);
	app.tailnet.run = Some(Run { step: step(1) });
}

/// Appends an account to the staged ones.
fn add(login: &str, tailnet: &str, shape: Shape) {
	if !nodes::is_staged() {
		nodes::stage(Vec::new());
	}
	let mut accounts = nodes::accounts();
	let id = accounts
		.iter()
		.map(|account| account.id)
		.max()
		.map_or(1, |highest| highest + 1);
	let status = Status {
		state: shape.state(),
		login: if login == "-" {
			String::new()
		} else {
			login.to_owned()
		},
		tailnet: tailnet.to_owned(),
		..Status::default()
	};
	accounts.push(Account { id, status: Arc::new(status) });
	nodes::stage(accounts);
}

/// Adds a computer to the staged account.
fn machine(name: &str, os: &str, ip: &str, offline: bool) -> Result<(), CommandError> {
	let mut accounts = nodes::accounts();
	let Some(account) = accounts.last_mut() else {
		return Err(CommandError::Failed(tr!("tailnet.script.no_account").into_owned()));
	};
	let ip: std::net::IpAddr = ip
		.parse()
		.map_err(|_| CommandError::Failed(tr!("tailnet.script.bad_address", ip = ip)))?;
	let mut status = (*account.status).clone();
	status.peers.push(Node {
		name:   name.to_owned(),
		dns:    format!("{name}.{}", status.tailnet),
		ip:     Some(ip),
		os:     os.to_owned(),
		online: !offline,
		login:  status.login.clone(),
		tags:   Vec::new(),
		ips:    vec![ip],
		ssh:    Vec::new(),
		id:     ip.to_string(),
	});
	account.status = Arc::new(status);
	nodes::stage(accounts);
	Ok(())
}

/// Picks computer `name` of the staged tailnets.
fn join(app: &mut Tern, name: &str) -> Result<(), CommandError> {
	let Some(machine) = nodes::machines(&nodes::accounts())
		.into_iter()
		.find(|machine| machine.node.name == name)
	else {
		return Err(CommandError::Failed(tr!("tailnet.script.no_computer", name = name)));
	};
	if app.tailnet.run.is_none() {
		super::read_saved(app);
	}
	app.tailnet.run = Some(Run { step: Step::Machines });
	super::start_join(app, machine, None);
	Ok(())
}

/// The setup asks `ask`.
fn ask(app: &mut Tern, ask: SetupAsk) -> Result<(), CommandError> {
	feed(app, vec![SetupEvent::Ask(ask)])
}

/// The setup is done with the computer being joined.
fn done(app: &mut Tern) -> Result<(), CommandError> {
	let Some(Step::Join(join)) = app.tailnet.run.as_ref().map(|run| &run.step) else {
		return Err(CommandError::Failed(tr!("tailnet.script.no_join").into_owned()));
	};
	let Some(ip) = join.machine.ip else {
		return Err(CommandError::Failed(tr!("tailnet.script.no_join").into_owned()));
	};
	let spec = HostSpec { host: ip.to_string(), port: DEFAULT_PORT, user: join.user.clone() };
	let name = join.machine.name.clone();
	super::apply(app, vec![SetupEvent::Done(SetupDone { spec, name })]);
	Ok(())
}
