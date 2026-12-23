//! A setup over the tailnet's own SSH client ([`stencil_tailnet::Ssh`]), for
//! a device with no `ssh` of its own: a phone signed in to the user's
//! tailnet.
//!
//! Tern itself at the peer's tailnet address is asked first ([`knock`]): a
//! service that answers there with a key this device is let in by (its own
//! key, or its Tailscale identity) needs no setup, only its key pinned. Else
//! the peer is logged in to over SSH through the tailnet, as the account
//! the user names (asked for, and again when the host does not take it), and
//! the flow ([`super::flow`]) goes on over that login.
//!
//! Every direct way the setup tries to Tern is over the tailnet the computer
//! was picked from, or not at all: an address another network (or another
//! tailnet of the device) has too may be another machine's. When that
//! tailnet is not the one that has the address, the knock is skipped and the
//! host is saved by its endpoint id alone.

use std::{io::Read, net::IpAddr, path::Path, sync::Arc, time::Duration};

use stencil_net::{overlay, pins::KnownHosts, tailscale::Node};
use stencil_tailnet::{Ask, Error, Ssh, SshLogin, Tailnet};

use super::{
	Events, Halt, Over, SetupAsk, SetupDone, SetupEvent, SetupOptions, SetupStep, Shared, enter,
	flow,
	flow::last_line,
	shell::{End, Ran, Scratch, Shell, flooded, pump},
};
use crate::daemon::remote::{
	DEFAULT_PORT, HostSpec,
	client::{self, ConnectError, Options},
};

/// The SSH port of a tailnet computer.
const SSH_PORT: u16 = 22;

/// How long reaching the host's SSH port may take.
const REACH_TIMEOUT: Duration = Duration::from_secs(10);

/// How long each of the two knocks on Tern waits for an answer.
const KNOCK_TIMEOUT: Duration = Duration::from_secs(3);

/// The file in the scratch folder that pins the key a knock was answered
/// with, apart from the empty one the flow's probes use.
const KNOCK_HOSTS: &str = "knock_hosts";

/// The setup over the tailnet: knocks on Tern, else logs in over SSH, then
/// the flow.
pub(super) fn setup(
	over: Over,
	options: &SetupOptions,
	shared: &Arc<Shared>,
	events: &Arc<Events>,
	emit: &mut dyn FnMut(SetupEvent),
) -> Result<SetupDone, Halt> {
	enter(SetupStep::Login, emit);
	let step = SetupStep::Login;
	let Over { tailnet, peer, user } = over;
	let Some(ip) = peer.ip else {
		return Err(Halt::failed(
			step,
			stencil_i18n::tr!(
				"daemon.remote_setup.tailnet_no_address",
				name = stencil_i18n::Arg::display(&peer.name),
			),
		));
	};
	let scratch = Scratch::new().map_err(|e| {
		Halt::failed(
			step,
			stencil_i18n::tr!(
				"daemon.remote_setup.make_temporary_folder",
				e = stencil_i18n::Arg::display(&e),
			),
		)
	})?;
	let spec = HostSpec { host: ip.to_string(), port: DEFAULT_PORT, user: user.clone() };
	// Only over the tailnet the computer was picked from: another network may
	// have the same address, and a key learned there is another machine's.
	let knocked = overlaid(&tailnet, ip)
		.then(|| knock(&spec, scratch.path()))
		.flatten();
	if let Some(fingerprint) = knocked {
		shared.check()?;
		let known = KnownHosts::at(&options.known_hosts);
		known.trust(&spec.authority(), &fingerprint).map_err(|e| {
			Halt::failed(
				step,
				stencil_i18n::tr!(
					"daemon.remote_setup.pin_s_key",
					host = stencil_i18n::Arg::display(&peer.name),
					value_1 = stencil_i18n::Arg::display(&(known.path().display())),
					e = stencil_i18n::Arg::display(&e),
				),
			)
		})?;
		return Ok(SetupDone { spec, name: peer.name });
	}
	shared.check()?;
	let key = crate::device::key(&stencil_secrets::secrets())
		.map_err(|e| Halt::failed(step, crate::device::unavailable(&e)))?;
	let key = key.to_openssh().to_owned();
	let (account, ssh) = account(
		shared,
		events,
		user,
		|account| {
			let login = SshLogin {
				host:      ip,
				port:      SSH_PORT,
				user:      account.to_owned(),
				key:       Some(key.clone()),
				host_keys: peer.ssh.clone(),
				timeout:   REACH_TIMEOUT,
			};
			let ssh = Arc::new(tailnet.ssh(login, asker(shared, events))?);
			// A cancel that came before the connection was known closes it
			// here, and a later one through the slot.
			*shared.ssh.lock() = Some(Arc::clone(&ssh));
			if shared.canceled() {
				ssh.close();
			}
			ssh.login().map(|()| ssh)
		},
		|error| failure(step, &peer, &error),
	)?;
	let peer = Peer { node: peer, ip, user: account, ssh, tailnet, shared, scratch };
	flow::run(&peer, options, shared, &peer.node.name, emit)
}

/// Whether datagrams to `ip` go over `tailnet`'s own network and no other:
/// the overlay that has the address is that one.
fn overlaid(tailnet: &Arc<Tailnet>, ip: IpAddr) -> bool {
	overlay::reaching(ip)
		.is_some_and(|found| std::ptr::addr_eq(Arc::as_ptr(&found), Arc::as_ptr(tailnet)))
}

/// The key of the Tern service at `spec` when it lets this device in: the
/// first knock, with nothing pinned, learns the key it presents; the
/// second, with that key pinned in a file of the scratch folder, whether a
/// login works (this device's key, or its Tailscale identity). `None` when
/// nothing answers, within [`KNOCK_TIMEOUT`], or the service does not let
/// this device in.
fn knock(spec: &HostSpec, scratch: &Path) -> Option<String> {
	let options = Options {
		known_hosts: scratch.join(KNOCK_HOSTS),
		timeout: KNOCK_TIMEOUT,
		..Options::default()
	};
	let Err(ConnectError::UnknownHost { fingerprint }) = client::probe(spec, &options) else {
		return None;
	};
	KnownHosts::at(&options.known_hosts)
		.trust(&spec.authority(), &fingerprint)
		.inspect_err(|error| tracing::debug!(%error, "remote setup knock cannot pin"))
		.ok()?;
	match client::probe(spec, &options) {
		Ok(_) => Some(fingerprint),
		Err(error) => {
			tracing::debug!(%error, "remote setup knock not let in");
			None
		},
	}
}

/// Logs in as an account, which `given` names, else the user is asked for
/// one; `attempt` tries it, and the user is asked again, the account the
/// host did not take named, for as long as the host refuses. The account
/// and what `attempt` made; `fail` says what a failure other than a refusal
/// means.
///
/// # Errors
/// [`Halt::Canceled`] when the setup is given up or canceled meanwhile,
/// else `fail`'s.
fn account<T>(
	shared: &Shared,
	events: &Events,
	given: Option<String>,
	mut attempt: impl FnMut(&str) -> Result<T, Error>,
	fail: impl Fn(Error) -> Halt,
) -> Result<(String, T), Halt> {
	let mut next = given.map(|user| user.trim().to_owned());
	let mut refused = None;
	loop {
		let Some(account) = next.take().filter(|user| !user.is_empty()) else {
			let answer = shared
				.ask(events, SetupAsk::User { refused: refused.clone() })
				.ok_or(Halt::Canceled)?;
			next = Some(answer.trim().to_owned());
			continue;
		};
		shared.check()?;
		match attempt(&account) {
			Ok(made) => return Ok((account, made)),
			Err(Error::Denied(_)) if !shared.canceled() => refused = Some(account),
			Err(error) => {
				shared.check()?;
				return Err(fail(error));
			},
		}
	}
}

/// What answers the SSH login's questions: each reaches the user as a
/// [`SetupAsk`], one to one. A confirmation in the browser waits for no
/// answer.
fn asker(
	shared: &Arc<Shared>,
	events: &Arc<Events>,
) -> impl Fn(Ask) -> Option<String> + Send + Sync + 'static {
	let (shared, events) = (Arc::clone(shared), Arc::clone(events));
	move |ask| match ask {
		Ask::Password { user, retry } => shared.ask(&events, SetupAsk::Password { user, retry }),
		Ask::Prompt { text, echo } => shared.ask(&events, SetupAsk::Prompt { text, echo }),
		Ask::Browse { url } => {
			events.emit(SetupEvent::Ask(SetupAsk::Browse { url }));
			Some(String::new())
		},
	}
}

/// What went wrong at `step`, as one or two short sentences for the user:
/// what helps, per system of the peer when nothing answers on its SSH port.
fn failure(step: SetupStep, peer: &Node, error: &Error) -> Halt {
	let name = &peer.name;
	let said = match error {
		Error::Unreachable(_) | Error::Refused(_) => silent(peer),
		Error::Denied(_) => stencil_i18n::tr!(
			"daemon.remote_setup.tailnet_denied",
			name = stencil_i18n::Arg::display(name),
		),
		Error::HostKey(_) => stencil_i18n::tr!(
			"daemon.remote_setup.tailnet_host_key",
			name = stencil_i18n::Arg::display(name),
		),
		Error::NotRunning => {
			stencil_i18n::tr!("daemon.remote_setup.tailnet_not_running").into_owned()
		},
		Error::Closed => stencil_i18n::tr!(
			"daemon.remote_setup.tailnet_closed",
			name = stencil_i18n::Arg::display(name),
		),
		Error::Unavailable(why) | Error::Failed(why) => format!("{name}: {why}"),
	};
	Halt::failed(step, said)
}

/// What helps when nothing answers on `peer`'s SSH port, by its system:
/// Tailscale SSH on Linux, Remote Login on a Mac, the OpenSSH Server on
/// Windows; on any, Tern's own setting that lets Tailscale devices in, or a
/// pairing link. A computer that is off answers nothing either.
fn silent(peer: &Node) -> String {
	let name = &peer.name;
	if !peer.online {
		return stencil_i18n::tr!(
			"daemon.remote_setup.tailnet_offline",
			name = stencil_i18n::Arg::display(name),
		);
	}
	match peer.os.to_ascii_lowercase().as_str() {
		"linux" => stencil_i18n::tr!(
			"daemon.remote_setup.tailnet_ssh_linux",
			name = stencil_i18n::Arg::display(name),
		),
		"macos" | "darwin" => stencil_i18n::tr!(
			"daemon.remote_setup.tailnet_ssh_macos",
			name = stencil_i18n::Arg::display(name),
		),
		"windows" => stencil_i18n::tr!(
			"daemon.remote_setup.tailnet_ssh_windows",
			name = stencil_i18n::Arg::display(name),
		),
		_ => stencil_i18n::tr!(
			"daemon.remote_setup.tailnet_ssh_other",
			name = stencil_i18n::Arg::display(name),
		),
	}
}

/// A computer of the tailnet logged in to over its SSH port, the commands
/// running over that login. Dropping it ends the connection.
struct Peer<'a> {
	/// The computer.
	node:    Node,
	/// Its tailnet address, where the way there starts.
	ip:      IpAddr,
	/// The account logged in as.
	user:    String,
	/// The login.
	ssh:     Arc<Ssh>,
	/// The network the computer was picked from, the only one its
	/// addresses are taken to belong to.
	tailnet: Arc<Tailnet>,
	/// The cancel flag.
	shared:  &'a Shared,
	/// The private folder.
	scratch: Scratch,
}

impl Shell for Peer<'_> {
	fn host(&self) -> &str {
		&self.node.name
	}

	fn scratch(&self) -> &Path {
		self.scratch.path()
	}

	/// Runs `remote` over the login, feeding it `input`; `on_pair` hears
	/// each `@key=value` line as it comes. Canceling closes the login.
	fn run(
		&self,
		step: SetupStep,
		remote: &str,
		input: Option<&mut (dyn Read + Send)>,
		on_pair: &mut dyn FnMut(&str, &str),
	) -> Result<Ran, Halt> {
		self.shared.check()?;
		let started = self.ssh.run(remote, input.is_some());
		self.shared.check()?;
		let mut running = started.map_err(|e| failure(step, &self.node, &e))?;
		let stdin = running.stdin.take();
		let answers =
			pump(stdin, Some(&mut running.stdout), Some(&mut running.stderr), input, on_pair, &|| {
				self.ssh.close();
			});
		let status = running.wait();
		self.shared.check()?;
		let (pairs, stderr) = answers.ok_or_else(|| flooded(step, self.host()))?;
		let status = status.map_err(|e| failure(step, &self.node, &e))?;
		tracing::debug!(?step, status, "remote command ended");
		Ok(Ran { status: End(Some(status)), pairs, stderr })
	}

	/// The login itself ended at `step` (status 255), printing `stderr`.
	fn connection_failure(&self, step: SetupStep, stderr: &str) -> Halt {
		let host = self.host();
		Halt::failed(step, match last_line(stderr) {
			Some(line) => format!("{host}: {line}"),
			None => stencil_i18n::tr!(
				"daemon.remote_setup.tailnet_ended",
				host = stencil_i18n::Arg::display(&host),
			),
		})
	}

	/// The peer's tailnet address.
	fn first(&self) -> Option<String> {
		Some(self.ip.to_string())
	}

	fn user(&self) -> Option<String> {
		Some(self.user.clone())
	}

	/// The peer's own tailnet addresses are on a private network.
	fn private(&self, ip: IpAddr) -> bool {
		ip == self.ip || self.node.ips.contains(&ip)
	}

	/// Only addresses the tailnet it was picked from has: on any other
	/// network an address may be another machine's.
	fn direct(&self, ip: IpAddr) -> bool {
		overlaid(&self.tailnet, ip)
	}
}

#[cfg(test)]
mod tests {
	use std::{sync::atomic::Ordering, thread, time::Duration};

	use stencil_thread::{Builder, Qos};

	use super::*;

	/// A tailnet computer of `os`, online or not.
	fn node(os: &str, online: bool) -> Node {
		Node {
			name: String::from("spark"),
			dns: String::from("spark.tail.ts.net"),
			ip: Some("100.97.1.2".parse().unwrap()),
			os: os.to_owned(),
			online,
			login: String::from("can@example.com"),
			tags: Vec::new(),
			ips: vec!["100.97.1.2".parse().unwrap()],
			ssh: Vec::new(),
			id: String::from("n1"),
		}
	}

	/// What a thread that answers the setup's questions saw: the thread
	/// takes the events as they come, answering each question with the
	/// next of `answers` (`None` gives up) until it has none left.
	fn answering(
		rx: flume::Receiver<SetupEvent>,
		shared: Arc<Shared>,
		answers: Vec<Option<&'static str>>,
	) -> thread::JoinHandle<Vec<SetupAsk>> {
		let answers = move || {
			let mut asked = Vec::new();
			for answer in answers {
				let Ok(SetupEvent::Ask(ask)) = rx.recv_timeout(Duration::from_secs(5)) else {
					break;
				};
				asked.push(ask);
				shared.answers.give(answer.map(str::to_owned));
			}
			asked
		};
		Builder::new("test-user", Qos::User)
			.spawn(answers)
			.expect("a thread")
	}

	/// A setup's shared state and where it reports.
	fn parts() -> (Arc<Shared>, Arc<Events>, flume::Receiver<SetupEvent>) {
		let (tx, rx) = flume::unbounded();
		let events = Arc::new(Events { tx, wake: stencil_thread::Wake::Noop });
		(Arc::new(Shared::default()), events, rx)
	}

	#[test]
	fn a_refused_account_is_asked_for_again_naming_it() {
		let (shared, events, rx) = parts();
		let user = answering(rx, Arc::clone(&shared), vec![Some(" root "), Some("can")]);
		let mut tried = Vec::new();
		let got = account(
			&shared,
			&events,
			None,
			|account| {
				tried.push(account.to_owned());
				if account == "can" {
					Ok(7)
				} else {
					Err(Error::Denied(String::from("no")))
				}
			},
			|_| Halt::Canceled,
		);
		assert!(matches!(&got, Ok((account, 7)) if account == "can"));
		assert_eq!(tried, ["root", "can"]);
		assert_eq!(user.join().unwrap(), [SetupAsk::User { refused: None }, SetupAsk::User {
			refused: Some(String::from("root")),
		},]);
	}

	#[test]
	fn a_given_account_is_tried_before_anything_is_asked() {
		let (shared, events, rx) = parts();
		let got =
			account(&shared, &events, Some(String::from("can")), |a| Ok(a.len()), |_| Halt::Canceled);
		assert!(matches!(&got, Ok((account, 3)) if account == "can"));
		assert!(rx.try_recv().is_err());
		// The account the host refuses is asked for, naming it.
		let (shared, events, rx) = parts();
		let user = answering(rx, Arc::clone(&shared), vec![Some("me")]);
		let got = account(
			&shared,
			&events,
			Some(String::from("can")),
			|account| {
				if account == "me" {
					Ok(())
				} else {
					Err(Error::Denied(String::new()))
				}
			},
			|_| Halt::Canceled,
		);
		assert!(got.is_ok());
		assert_eq!(user.join().unwrap(), [SetupAsk::User { refused: Some(String::from("can")) }]);
	}

	#[test]
	fn any_other_failure_stops_the_login_with_its_sentence() {
		let (shared, events, _rx) = parts();
		let got = account(
			&shared,
			&events,
			Some(String::from("can")),
			|_| Err::<(), _>(Error::HostKey(String::from("changed"))),
			|error| failure(SetupStep::Login, &node("linux", true), &error),
		);
		let Err(Halt::Failed { step, error, needs_terminal }) = got else {
			panic!("the login should fail");
		};
		assert_eq!(step, SetupStep::Login);
		assert!(error.contains("spark") && error.contains("SSH key") && !needs_terminal);
	}

	#[test]
	fn canceling_releases_a_question_that_waits() {
		let (shared, events, rx) = parts();
		let waiting = {
			let (shared, events) = (Arc::clone(&shared), Arc::clone(&events));
			Builder::new("test-setup", Qos::User)
				.spawn(move || {
					account(&shared, &events, None, |_| Ok(()), |_| Halt::Canceled).map(|_| ())
				})
				.expect("a thread")
		};
		assert!(matches!(
			rx.recv_timeout(Duration::from_secs(5)),
			Ok(SetupEvent::Ask(SetupAsk::User { refused: None }))
		));
		shared.stop();
		assert!(matches!(waiting.join().unwrap(), Err(Halt::Canceled)));
		assert!(shared.cancel.load(Ordering::Relaxed));
	}

	#[test]
	fn the_logins_questions_reach_the_user_one_to_one() {
		let (shared, events, rx) = parts();
		let ask = asker(&shared, &events);
		let user = answering(rx, Arc::clone(&shared), vec![Some("hunter2"), Some("123456")]);
		assert_eq!(
			ask(Ask::Password { user: String::from("can"), retry: true }).as_deref(),
			Some("hunter2")
		);
		assert_eq!(
			ask(Ask::Prompt { text: String::from("Verification code:"), echo: true }).as_deref(),
			Some("123456")
		);
		assert_eq!(user.join().unwrap(), [
			SetupAsk::Password { user: String::from("can"), retry: true },
			SetupAsk::Prompt { text: String::from("Verification code:"), echo: true },
		]);
		// Tailscale's confirmation waits for no one.
		let url = String::from("https://login.tailscale.com/a/x");
		assert_eq!(ask(Ask::Browse { url }).as_deref(), Some(""));
	}

	#[test]
	fn a_silent_ssh_port_says_what_helps_on_that_system() {
		let says = |os: &str| silent(&node(os, true));
		let linux = says("linux");
		assert!(linux.contains("spark") && linux.contains("tailscale set --ssh"));
		let mac = says("macOS");
		assert!(mac.contains("Remote Login") && mac.contains("System Settings"));
		let windows = says("windows");
		assert!(windows.contains("OpenSSH Server"));
		let other = says("freebsd");
		assert!(!other.contains("tailscale set --ssh") && !other.contains("Remote Login"));
		// On any of them, Tern's own setting, as Settings calls it.
		let switch = stencil_i18n::tr!("prefs.hosts.tailscale_devices");
		for text in [&linux, &mac, &windows, &other] {
			assert!(text.contains(&*switch), "{text}");
		}
		let off = silent(&node("linux", false));
		assert!(off.contains("offline") && !off.contains("tailscale set --ssh"));
	}

	#[test]
	fn refused_and_silent_ports_read_alike() {
		let peer = node("windows", true);
		let said = |error: Error| match failure(SetupStep::Login, &peer, &error) {
			Halt::Failed { error, .. } => error,
			Halt::Canceled => panic!("not canceled"),
		};
		assert_eq!(said(Error::Refused(String::new())), said(Error::Unreachable(String::new())));
		assert!(said(Error::Denied(String::new())).contains("spark"));
		assert!(said(Error::Failed(String::from("handshake failed"))).ends_with("handshake failed"));
	}
}
