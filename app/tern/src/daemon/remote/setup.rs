//! Setting a machine up to be reached from Tern, over the system's `ssh`
//! (which brings `~/.ssh/config`, the agent, `ProxyJump` and `ssh`'s own
//! `known_hosts` along): `tern remote setup DESTINATION` and the Add remote
//! host dialog ([`Setup::start`], a desktop's); or, where there is no `ssh`
//! (a phone), over the tailnet's own SSH client ([`Setup::over`]). The
//! flow below the login is one implementation ([`flow`]), run on whatever
//! [`shell`] reaches the host: [`system`] or [`tailnet`].
//!
//! A [`Setup`] runs on its own thread and reports each [`SetupStep`]:
//! 1. **Login**: over `ssh`, `ssh -G` names the host `ssh` reaches, then `ssh`
//!    logs in. On Unix that login is a control master, its socket in a private
//!    temporary folder, which every later command rides: a password or a new
//!    host key is asked about once. Without a terminal (the window) `ssh` runs
//!    with `BatchMode=yes`, and what it would have asked fails saying so
//!    ([`SetupEvent::Failed`]'s `needs_terminal`). Over the tailnet, Tern
//!    itself at the peer's tailnet address is asked first whether it lets this
//!    device in: then its key is pinned and the setup is done. Else the
//!    tailnet's SSH client logs in (Tailscale SSH, this device's key, a
//!    password or a code), asking the user through [`SetupEvent::Ask`] for the
//!    account and whatever the host asks.
//! 2. **Inspect**: one `sh` script reports the system, the CPU, the C library,
//!    a `tern` there and whether it runs, a Tern service already running, and
//!    the tools the next steps use. That names the build target. A Windows host
//!    (no `/bin/sh`, or a `uname` that says so) gets a PowerShell script
//!    instead, answering the same.
//! 3. **Install**, unless a `tern` there has what setting up takes (an older
//!    one, the system's included, is left as it is): the build service's newest
//!    build of that target (or Send to cloud's matching Linux architecture
//!    override), which the host downloads with `curl` or `wget` and checks, or
//!    else this machine downloads, checks and sends through `ssh`; unpacked
//!    into `~/.local/share/tern/build` and linked as `~/.local/bin/tern`. Never
//!    `sudo`. On macOS the zip's `Tern.app` (unzipped with `ditto`, which keeps
//!    its signature) replaces `~/Applications/Tern.app` by a rename, and
//!    `~/.local/bin/tern` links to its executable; later steps run the bundle's
//!    `Contents/MacOS/tern`. On Windows it goes where the installer puts Tern
//!    and the updater keeps it, `%LOCALAPPDATA%\Programs\Tern`, an entry in use
//!    set aside as `.<name>.old-<stamp>` as the updater does.
//! 4. **Service**: this device's key ([`crate::device`]) goes into
//!    `~/.ssh/authorized_keys` once. Unless a Tern service already runs there,
//!    `tern remote install --user` and systemd (lingering, so the service
//!    outlives the login; a login over `ssh` without a logind session reaches
//!    the lingering manager at `/run/user/<uid>`) or launchd start one. On
//!    macOS `--start` moves an older login agent to the user's background
//!    domain, so logging out of the desktop doesn't stop it. With neither
//!    manager, `tern remote serve --user` runs detached until the next reboot.
//!    Logged in as root, that is root's own service, serving root alone. A
//!    system service holds the port, so then nothing is started. On Windows the
//!    key goes into `%USERPROFILE%\.ssh\authorized_keys`, and `tern remote
//!    install --user` starts the user service (detached from the `ssh` session,
//!    whose processes end with it) and has it start at every sign-in. `tern
//!    remote host-key` says the service's key.
//! 5. **Route**: that key, learned over SSH, is pinned for its endpoint id. UDP
//!    8376 is probed at once on the host name `ssh` connects to (unless a
//!    `ProxyCommand` or `ProxyJump` carries `ssh`: the name is then the
//!    proxy's; over the tailnet, the peer's tailnet address) and on the host's
//!    own addresses, those this machine reaches over Tailscale or Cloudflare
//!    Mesh first, then private ones; the first, in that order, that answers
//!    with that key is the way there and pinned too, else the endpoint id
//!    through the relay is. No trust prompt follows. A system service's key is
//!    root's: then the first address that answers is taken, nothing is pinned,
//!    and the first connection asks as usual.
//!
//! Remote scripts are POSIX `sh` fed to `/bin/sh -s` (whatever the login
//! shell), their values quoted into the script; they answer in `@key=value`
//! lines, so what a login shell's startup files print is ignored. Windows
//! scripts are PowerShell fed the same way: the command `ssh` runs (in
//! `cmd.exe` or PowerShell, whichever is the server's shell) is Windows
//! PowerShell with an encoded bootstrap ([`scripts::bootstrap`]) that reads the
//! script's length in bytes from standard input, so neither shell's
//! quoting nor `cmd.exe`'s line limit applies.

mod flow;
mod host;
mod scripts;
mod shell;
#[cfg(desktop)]
mod system;
mod tailnet;

use std::{
	fmt, io,
	path::PathBuf,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::{Duration, Instant},
};

use flume::{Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;
use stencil_net::tailscale::Node;
use stencil_tailnet::{Ssh, Tailnet};
use stencil_window::grammar::Grammar;
#[cfg(desktop)]
pub(super) use system::main;

use super::HostSpec;

/// How often a waiting question looks at the cancel flag.
const TICK: Duration = Duration::from_millis(50);

/// What a setup needs besides the destination.
#[derive(Clone, Debug)]
pub struct SetupOptions {
	/// Whether `ssh` may ask (a password, a passphrase, a new host key) on
	/// this process's terminal; otherwise it runs with `BatchMode=yes`. Only
	/// the system's `ssh` asks there.
	pub interactive: bool,
	/// The `known_hosts` the host's key is pinned in
	/// ([`known_hosts_path`](super::known_hosts_path)).
	pub known_hosts: PathBuf,
}

/// A computer of the user's tailnet to set up through the tailnet's own SSH
/// client ([`Setup::over`]).
#[derive(Clone)]
pub struct Over {
	/// The embedded node whose network reaches it.
	pub tailnet: Arc<Tailnet>,
	/// The computer.
	pub peer:    Node,
	/// The account to log in as there; asked for when `None` (or when the
	/// host does not take it).
	pub user:    Option<String>,
}

/// A step of a setup, in order; scenarios spell it by its word
/// (`remote setup-step install`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum SetupStep {
	/// Logging in over SSH.
	#[op("login")]
	Login,
	/// Finding out what the host is and has.
	#[op("inspect")]
	Inspect,
	/// Installing Tern there (or finding it there).
	#[op("install")]
	Install,
	/// Letting this device in and starting the service.
	#[op("service")]
	Service,
	/// Pinning the host's key and choosing how to reach it.
	#[op("route")]
	Route,
}

impl SetupStep {
	/// The step as a person reads it while it runs ("Logging in").
	pub fn describe(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Login => stencil_i18n::tr!("daemon.remote_setup.logging_ssh"),
			Self::Inspect => stencil_i18n::tr!("daemon.remote_setup.looking_around"),
			Self::Install => stencil_i18n::tr!("daemon.remote_setup.installing"),
			Self::Service => stencil_i18n::tr!("daemon.remote_setup.starting_s_service"),
			Self::Route => stencil_i18n::tr!("daemon.remote_setup.finding_way_there"),
		}
	}
}

/// What a setup reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupEvent {
	/// A step started.
	Step(SetupStep),
	/// One line on how the current step goes ("Downloading Tern 0.5.1 on
	/// spark…").
	Note(String),
	/// Done: the host is ready to add.
	Done(SetupDone),
	/// Stopped at `step`.
	Failed {
		/// The step that failed.
		step:           SetupStep,
		/// Why, as one sentence.
		error:          String,
		/// `ssh` wanted to ask something (a password, a passphrase, a new
		/// host key) that `BatchMode` refused: running the setup in a
		/// terminal would let it.
		needs_terminal: bool,
	},
	/// The setup waits for the user's answer ([`Setup::answer`]). Only a
	/// setup over the tailnet asks: the system's `ssh` asks on its terminal.
	Ask(SetupAsk),
}

/// What a setup over the tailnet asks the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupAsk {
	/// Which account to log in to there; `refused`: the one just tried,
	/// which the host did not take.
	User {
		/// The account the host refused.
		refused: Option<String>,
	},
	/// The account's password, used once and not kept; `retry`: the last
	/// one did not work.
	Password {
		/// The account.
		user:  String,
		/// Whether the last password was wrong.
		retry: bool,
	},
	/// A question of the host's own (a verification code), `echo` saying
	/// whether the answer may show as it is typed.
	Prompt {
		/// What the host asks.
		text: String,
		/// Whether the answer may show.
		echo: bool,
	},
	/// Tailscale lets the user in only after they confirmed at `url`; no
	/// answer, it goes on by itself.
	Browse {
		/// Where to confirm.
		url: String,
	},
}

/// A host set up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupDone {
	/// How Tern reaches it: `user@host` over UDP, else `user@<endpoint id>`
	/// through the relay. Its key is pinned already, unless only root may
	/// read it (a system service's): then the first connection asks.
	pub spec: HostSpec,
	/// The destination as the user named it (the computer's name, over the
	/// tailnet), to name the host by.
	pub name: String,
}

/// A setup under way on its own thread, reporting [`SetupEvent`]s and
/// waking whoever polls. Dropping it cancels.
#[derive(Debug)]
pub struct Setup {
	/// What the thread and [`Setup::cancel`] share.
	shared: Arc<Shared>,
	/// What it reports.
	events: Receiver<SetupEvent>,
}

impl Setup {
	/// Sets up `destination`: what `ssh` takes (an `~/.ssh/config` alias or
	/// `[user@]host`), optionally with `:port` for SSH's port. `wake` is
	/// called at every event.
	///
	/// # Errors
	/// The thread could not start.
	#[cfg(desktop)]
	pub fn start(
		destination: &str,
		options: SetupOptions,
		wake: stencil_thread::Wake,
	) -> io::Result<Self> {
		let destination = destination.trim().to_owned();
		Self::spawn(wake, move |shared, events| {
			let mut emit = |event| events.emit(event);
			work(shared, &mut emit, |emit| system::setup(&destination, &options, shared, emit));
		})
	}

	/// Sets up a computer of the user's tailnet through the tailnet's own
	/// SSH client, where there is no `ssh` to run: Tern itself at the
	/// peer's address is asked first whether it lets this device in, and
	/// only else is the host logged in to (asking for the account, the
	/// password or a code through [`SetupEvent::Ask`]). `wake` is called at
	/// every event.
	///
	/// # Errors
	/// The thread could not start.
	pub fn over(over: Over, options: SetupOptions, wake: stencil_thread::Wake) -> io::Result<Self> {
		Self::spawn(wake, move |shared, events| {
			let mut emit = |event| events.emit(event);
			work(shared, &mut emit, |emit| tailnet::setup(over, &options, shared, events, emit));
		})
	}

	/// Starts the thread, which runs `run` with what it shares with the
	/// setup and where it reports.
	fn spawn(
		wake: stencil_thread::Wake,
		run: impl FnOnce(&Arc<Shared>, &Arc<Events>) + Send + 'static,
	) -> io::Result<Self> {
		let shared = Arc::new(Shared::default());
		let (tx, events) = flume::unbounded();
		let (worker, reports) = (Arc::clone(&shared), Arc::new(Events { tx, wake }));
		stencil_thread::Builder::new("tern-remote-setup", stencil_thread::Qos::User)
			.spawn(move || run(&worker, &reports))?;
		Ok(Self { shared, events })
	}

	/// The events reported since the last poll, in order.
	pub fn poll(&self) -> Vec<SetupEvent> {
		let mut events = Vec::new();
		while let Ok(event) = self.events.try_recv() {
			events.push(event);
		}
		events
	}

	/// Answers the last [`SetupEvent::Ask`]; `None` gives the setup up.
	pub fn answer(&self, answer: Option<String>) {
		match answer {
			Some(_) => self.shared.answers.give(answer),
			None => self.shared.stop(),
		}
	}

	/// Stops the setup: kills its `ssh` or closes its connection, and
	/// releases a question that waits for an answer; nothing but a
	/// [`SetupEvent::Failed`] already under way follows.
	pub fn cancel(&self) {
		self.shared.stop();
	}
}

impl Drop for Setup {
	fn drop(&mut self) {
		self.cancel();
	}
}

/// Where the setup thread reports: the queue [`Setup::poll`] reads, and
/// the wake that tells its owner.
struct Events {
	/// The queue.
	tx:   Sender<SetupEvent>,
	/// Whom to wake at each event.
	wake: stencil_thread::Wake,
}

impl Events {
	/// Reports `event` and wakes the owner.
	fn emit(&self, event: SetupEvent) {
		let _ = self.tx.send(event);
		self.wake.wake();
	}
}

/// The answers [`Setup::answer`] gives to the question that waits.
struct Answers {
	/// Where answers go in.
	tx: Sender<Option<String>>,
	/// Where the waiting question takes them from.
	rx: Receiver<Option<String>>,
}

impl Default for Answers {
	fn default() -> Self {
		let (tx, rx) = flume::unbounded();
		Self { tx, rx }
	}
}

impl Answers {
	/// Hands `answer` to the question that waits (`None` gives it up).
	fn give(&self, answer: Option<String>) {
		let _ = self.tx.send(answer);
	}
}

/// What the setup thread and [`Setup::cancel`] share.
#[derive(Default)]
struct Shared {
	/// Set to stop.
	cancel:  AtomicBool,
	/// The `ssh` running a command now.
	#[cfg(desktop)]
	command: Mutex<Option<std::process::Child>>,
	/// The `ssh` control master the commands ride (Unix).
	#[cfg(desktop)]
	master:  Mutex<Option<std::process::Child>>,
	/// The tailnet's SSH connection the commands run over.
	ssh:     Mutex<Option<Arc<Ssh>>>,
	/// What the user answers.
	answers: Answers,
}

impl fmt::Debug for Shared {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Shared")
			.field("cancel", &self.canceled())
			.finish_non_exhaustive()
	}
}

impl Shared {
	/// Whether the setup was canceled.
	fn canceled(&self) -> bool {
		self.cancel.load(Ordering::Relaxed)
	}

	/// [`Halt::Canceled`] once canceled.
	fn check(&self) -> Result<(), Halt> {
		if self.canceled() {
			Err(Halt::Canceled)
		} else {
			Ok(())
		}
	}

	/// Cancels, kills every `ssh` (the thread reaps them), closes the
	/// tailnet's connection and releases a question that waits.
	fn stop(&self) {
		self.cancel.store(true, Ordering::Relaxed);
		#[cfg(desktop)]
		for slot in [&self.command, &self.master] {
			if let Some(child) = slot.lock().as_mut() {
				let _ = child.kill();
			}
		}
		self.answers.give(None);
		let ssh = self.ssh.lock().clone();
		if let Some(ssh) = ssh {
			ssh.close();
		}
	}

	/// Asks the user `ask` and waits for the answer, which is `None` once
	/// the setup is given up or canceled.
	fn ask(&self, events: &Events, ask: SetupAsk) -> Option<String> {
		// An answer given to no question is nobody's.
		while self.answers.rx.try_recv().is_ok() {}
		events.emit(SetupEvent::Ask(ask));
		loop {
			match self.answers.rx.recv_timeout(TICK) {
				Ok(answer) => return answer.filter(|_| !self.canceled()),
				Err(RecvTimeoutError::Timeout) if !self.canceled() => {},
				Err(_) => return None,
			}
		}
	}

	/// Ends what the thread started: the control master, if one runs, and
	/// the tailnet's connection.
	fn finish(&self) {
		#[cfg(desktop)]
		self.end_master();
		let ssh = self.ssh.lock().take();
		drop(ssh);
	}

	/// Ends the control master, if one runs.
	#[cfg(desktop)]
	fn end_master(&self) {
		let master = self.master.lock().take();
		if let Some(mut master) = master {
			let _ = master.kill();
			let _ = master.wait();
		}
	}
}

/// Why a setup stopped short of done.
enum Halt {
	/// [`Setup::cancel`].
	Canceled,
	/// A step failed (see [`SetupEvent::Failed`]).
	Failed {
		/// The step.
		step:           SetupStep,
		/// Why.
		error:          String,
		/// Whether a terminal would have helped.
		needs_terminal: bool,
	},
}

impl Halt {
	/// `step` failed for `error`, which a terminal would not help.
	fn failed(step: SetupStep, error: impl Into<String>) -> Self {
		Self::Failed { step, error: error.into(), needs_terminal: false }
	}
}

/// The setup thread: runs `run` and reports how it ended.
fn work(
	shared: &Shared,
	emit: &mut dyn FnMut(SetupEvent),
	run: impl FnOnce(&mut dyn FnMut(SetupEvent)) -> Result<SetupDone, Halt>,
) {
	let _span = tracing::info_span!("remote_setup").entered();
	let started = Instant::now();
	let outcome = run(emit);
	shared.finish();
	match outcome {
		Ok(done) => {
			tracing::info!(
				elapsed_ms = started.elapsed().as_millis(),
				relay = done.spec.endpoint_id().is_some(),
				"remote setup done"
			);
			emit(SetupEvent::Done(done));
		},
		Err(Halt::Canceled) => tracing::info!("remote setup canceled"),
		Err(Halt::Failed { step, error, needs_terminal }) => {
			tracing::warn!(?step, needs_terminal, "remote setup failed");
			emit(SetupEvent::Failed { step, error, needs_terminal });
		},
	}
}

/// Reports that `step` starts.
fn enter(step: SetupStep, emit: &mut dyn FnMut(SetupEvent)) {
	tracing::info!(?step, "remote setup step");
	emit(SetupEvent::Step(step));
}
