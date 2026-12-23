//! A setup over the system's `ssh` (which brings `~/.ssh/config`, the agent,
//! `ProxyJump` and `ssh`'s own `known_hosts` along): `tern remote setup
//! DESTINATION` and the Add remote host dialog.
//!
//! `ssh -G` names the host `ssh` reaches, then `ssh` logs in. On Unix that
//! login is a control master, its socket in a private temporary folder,
//! which every later command rides: a password or a new host key is asked
//! about once. Without a terminal (the window) `ssh` runs with
//! `BatchMode=yes`, and what it would have asked fails saying so
//! ([`SetupEvent::Failed`]'s `needs_terminal`).

use std::{
	fs::{self, File},
	io::{self, IsTerminal as _, Read},
	path::PathBuf,
	process::{Command, ExitCode, Stdio},
	thread,
	time::{Duration, Instant},
};

use super::{
	Halt, Setup, SetupDone, SetupEvent, SetupOptions, SetupStep, Shared, enter,
	flow::{self, last_line},
	shell::{End, Ran, Scratch, Shell, flooded, pump},
};

/// `ssh`'s `ConnectTimeout`: how long reaching the host may take.
const CONNECT_TIMEOUT: &str = "ConnectTimeout=10";

/// How long a login without a terminal may take, a security key's touch or
/// an agent's confirmation included.
const LOGIN_LIMIT: Duration = Duration::from_secs(60);

/// How often a waiting login looks at the master and the cancel flag.
const TICK: Duration = Duration::from_millis(50);

/// The usage line.
fn usage() -> std::borrow::Cow<'static, str> {
	stencil_i18n::tr!("daemon.remote_setup.usage")
}

/// The setup over `ssh`: logs in, then the flow.
pub(super) fn setup(
	typed: &str,
	options: &SetupOptions,
	shared: &Shared,
	emit: &mut dyn FnMut(SetupEvent),
) -> Result<SetupDone, Halt> {
	enter(SetupStep::Login, emit);
	let destination = Destination::parse(typed).map_err(|e| Halt::failed(SetupStep::Login, e))?;
	let ssh = System::new(destination, options.interactive, shared).map_err(|e| {
		Halt::failed(
			SetupStep::Login,
			stencil_i18n::tr!(
				"daemon.remote_setup.make_temporary_folder",
				e = stencil_i18n::Arg::display(&e),
			),
		)
	})?;
	ssh.login()?;
	flow::run(&ssh, options, shared, typed.trim(), emit)
}

/// Where the user asked to set up, as `ssh` takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Destination {
	/// `[user@]host`, `ssh`'s destination.
	target: String,
	/// The host as named (an alias, a name, an address), for messages.
	host:   String,
	/// SSH's port, when named.
	port:   Option<u16>,
}

impl Destination {
	/// `[ssh://][user@]host[:port]` (`[v6]:port` for an IPv6 address with a
	/// port).
	fn parse(text: &str) -> Result<Self, String> {
		let text = text.trim();
		let text = text.strip_prefix("ssh://").unwrap_or(text);
		let text = text.strip_suffix('/').unwrap_or(text);
		let bad = || format!("{text:?} isn't a host ssh can log in to");
		if text.is_empty() {
			return Err(stencil_i18n::tr!("daemon.remote_setup.name_host_set_up").into_owned());
		}
		if text.chars().any(|c| c.is_whitespace() || c.is_control()) {
			return Err(bad());
		}
		let (user, rest) = match text.rsplit_once('@') {
			Some(("", _)) => return Err(bad()),
			Some((user, rest)) => (Some(user), rest),
			None => (None, text),
		};
		let (host, port) = if let Some(inner) = rest.strip_prefix('[') {
			let (host, after) = inner.split_once(']').ok_or_else(bad)?;
			match after {
				"" => (host, None),
				after => (host, Some(after.strip_prefix(':').ok_or_else(bad)?)),
			}
		} else {
			match rest.split_once(':') {
				// A bare IPv6 address has several colons and no port.
				Some((host, port)) if !port.contains(':') => (host, Some(port)),
				_ => (rest, None),
			}
		};
		// A leading dash would be an option to `ssh`.
		if host.is_empty() || host.starts_with('-') || user.is_some_and(|u| u.starts_with('-')) {
			return Err(bad());
		}
		let port = port
			.map(|p| {
				p.parse::<u16>().ok().filter(|&p| p > 0).ok_or_else(|| {
					stencil_i18n::tr!("daemon.remote_setup.isn_port", p = format!("{:?}", p),)
				})
			})
			.transpose()?;
		let target = match user {
			Some(user) => format!("{user}@{host}"),
			None => host.to_owned(),
		};
		Ok(Self { target, host: host.to_owned(), port })
	}
}

/// What `ssh -G` says it would use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Effective {
	/// The host name or address it connects to (`HostName`).
	hostname: Option<String>,
	/// The user it logs in as.
	user:     Option<String>,
	/// Whether a `ProxyCommand` or `ProxyJump` carries the connection, so
	/// the host name need not be the host's address.
	proxied:  bool,
}

impl Effective {
	/// `ssh -G`'s output: a lowercase keyword and its value per line.
	fn parse(text: &str) -> Self {
		let mut out = Self::default();
		for line in text.lines() {
			let Some((keyword, value)) = line.trim().split_once(' ') else {
				continue;
			};
			let value = Some(value.trim().to_owned()).filter(|v| !v.is_empty());
			match keyword {
				"hostname" => out.hostname = value,
				"user" => out.user = value,
				"proxycommand" | "proxyjump" => {
					out.proxied |= value.is_some_and(|v| !v.eq_ignore_ascii_case("none"));
				},
				_ => {},
			}
		}
		out
	}
}

/// `ssh` to the destination, the commands riding one control master on
/// Unix. Dropping it ends the master.
struct System<'a> {
	/// Where.
	destination: Destination,
	/// Whether `ssh` may ask on the terminal.
	interactive: bool,
	/// What `ssh -G` says it would use.
	resolved:    Effective,
	/// The cancel flag and the children.
	shared:      &'a Shared,
	/// The control socket (Unix).
	control:     Option<PathBuf>,
	/// The private folder.
	scratch:     Scratch,
}

impl Drop for System<'_> {
	fn drop(&mut self) {
		self.shared.end_master();
	}
}

impl<'a> System<'a> {
	/// `ssh` to `destination`.
	///
	/// # Errors
	/// The private folder could not be made.
	fn new(destination: Destination, interactive: bool, shared: &'a Shared) -> io::Result<Self> {
		let scratch = Scratch::new()?;
		let control = cfg!(unix).then(|| scratch.path().join("c"));
		let mut system = Self {
			destination,
			interactive,
			resolved: Effective::default(),
			shared,
			control,
			scratch,
		};
		system.resolved = system.effective();
		Ok(system)
	}

	/// `ssh` itself failed at `step`, printing `stderr`.
	fn ssh_failure(&self, step: SetupStep, stderr: &str) -> Halt {
		let (error, needs_terminal) = classify(stderr, self.interactive, &self.destination.host);
		Halt::Failed { step, error, needs_terminal }
	}

	/// `ssh` with nothing but how to reach the host: the port, and on
	/// Windows without a console window unless it may ask.
	fn bare(&self) -> Command {
		let mut command = Command::new("ssh");
		if !self.interactive {
			stencil_os::console::windowless(&mut command);
		}
		if let Some(port) = self.destination.port {
			command.arg("-p").arg(port.to_string());
		}
		command
	}

	/// `ssh` with the setup's options and the control socket.
	fn ssh(&self) -> Command {
		let mut command = self.bare();
		command.args(["-o", CONNECT_TIMEOUT, "-o", "LogLevel=ERROR"]);
		if !self.interactive {
			command.args(["-o", "BatchMode=yes"]);
		}
		if let Some(control) = &self.control {
			command.arg("-S").arg(control);
		}
		command
	}

	/// What `ssh -G` says it would connect to; nothing when it cannot say.
	fn effective(&self) -> Effective {
		let mut command = self.bare();
		command
			.arg("-G")
			.arg("--")
			.arg(&self.destination.target)
			.stdin(Stdio::null())
			.stderr(Stdio::null());
		match command.output() {
			Ok(out) if out.status.success() => Effective::parse(&String::from_utf8_lossy(&out.stdout)),
			Ok(out) => {
				tracing::debug!(status = %out.status, "ssh -G failed");
				Effective::default()
			},
			Err(error) => {
				tracing::debug!(%error, "ssh -G did not run");
				Effective::default()
			},
		}
	}

	/// Logs in: on Unix starts the control master and waits for its socket,
	/// elsewhere runs `true`.
	fn login(&self) -> Result<(), Halt> {
		let _span = tracing::debug_span!("remote_setup_login").entered();
		let step = SetupStep::Login;
		let Some(control) = &self.control else {
			let ran = self.run(step, "true", None, &mut |_, _| {})?;
			return ran
				.status
				.success()
				.ok_or_else(|| self.ssh_failure(step, &ran.stderr));
		};
		let log = self.scratch.path().join("master.log");
		let file =
			File::create(&log).map_err(|e| Halt::failed(step, format!("{}: {e}", log.display())))?;
		let master = self
			.ssh()
			.args(["-M", "-N", "-o", "ControlPersist=no", "--"])
			.arg(&self.destination.target)
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(file)
			.spawn()
			.map_err(|e| spawn_failure(step, &e))?;
		*self.shared.master.lock() = Some(master);
		let started = Instant::now();
		loop {
			self.shared.check()?;
			if control.exists() {
				return Ok(());
			}
			let exited = match self.shared.master.lock().as_mut() {
				Some(master) => master.try_wait().map(|status| status.is_some()),
				None => Ok(true),
			};
			match exited {
				Ok(false) => {},
				Ok(true) => {
					self.shared.check()?;
					let text = fs::read_to_string(&log).unwrap_or_default();
					return Err(self.ssh_failure(step, &text));
				},
				Err(error) => {
					return Err(Halt::failed(
						step,
						stencil_i18n::tr!(
							"daemon.remote_setup.ssh",
							error = stencil_i18n::Arg::display(&error),
						),
					));
				},
			}
			if !self.interactive && started.elapsed() > LOGIN_LIMIT {
				return Err(Halt::failed(
					step,
					stencil_i18n::tr!(
						"daemon.remote_setup.ssh_didn_log_within_s",
						host = stencil_i18n::Arg::display(&self.host()),
						as_secs = stencil_i18n::Arg::display(&LOGIN_LIMIT.as_secs()),
					),
				));
			}
			thread::sleep(TICK);
		}
	}
}

impl Shell for System<'_> {
	fn host(&self) -> &str {
		&self.destination.host
	}

	fn scratch(&self) -> &std::path::Path {
		self.scratch.path()
	}

	/// Runs `remote` there (through the master when there is one), feeding
	/// it `input`; `on_pair` hears each `@key=value` line as it comes.
	/// Canceling kills it.
	fn run(
		&self,
		step: SetupStep,
		remote: &str,
		input: Option<&mut (dyn Read + Send)>,
		on_pair: &mut dyn FnMut(&str, &str),
	) -> Result<Ran, Halt> {
		self.shared.check()?;
		let mut command = self.ssh();
		if self.control.is_some() {
			command.args(["-o", "ControlMaster=no"]);
		}
		let mut child = command
			.args(["-T", "--"])
			.arg(&self.destination.target)
			.arg(remote)
			.stdin(if input.is_some() {
				Stdio::piped()
			} else {
				Stdio::null()
			})
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn()
			.map_err(|e| spawn_failure(step, &e))?;
		let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
		*self.shared.command.lock() = Some(child);
		if self.shared.canceled() {
			self.shared.stop();
		}
		let answers = pump(stdin, stdout, stderr, input, on_pair, &|| {
			if let Some(child) = self.shared.command.lock().as_mut() {
				let _ = child.kill();
			}
		});
		let child = self.shared.command.lock().take();
		let status = child
			.map(|mut child| child.wait())
			.transpose()
			.map_err(|e| {
				Halt::failed(
					step,
					stencil_i18n::tr!("daemon.remote_setup.ssh_2", e = stencil_i18n::Arg::display(&e),),
				)
			})?;
		self.shared.check()?;
		let status = status.ok_or(Halt::Canceled)?;
		let (pairs, stderr) = answers.ok_or_else(|| flooded(step, self.host()))?;
		tracing::debug!(?step, code = status.code(), "remote command ended");
		Ok(Ran { status: End(status.code()), pairs, stderr })
	}

	/// `ssh` itself failed at `step`, printing `stderr`.
	fn connection_failure(&self, step: SetupStep, stderr: &str) -> Halt {
		self.ssh_failure(step, stderr)
	}

	/// The host name `ssh` connects to (as typed when `ssh -G` said
	/// nothing), unless a proxy carries `ssh` there.
	fn first(&self) -> Option<String> {
		(!self.resolved.proxied).then(|| {
			self
				.resolved
				.hostname
				.clone()
				.unwrap_or_else(|| self.destination.host.clone())
		})
	}

	fn user(&self) -> Option<String> {
		self.resolved.user.clone()
	}
}

/// The failure to start `ssh` at `step`.
fn spawn_failure(step: SetupStep, error: &io::Error) -> Halt {
	if error.kind() == io::ErrorKind::NotFound {
		Halt::failed(step, stencil_i18n::tr!("daemon.remote_setup.there_s_no_ssh_machine_log"))
	} else {
		Halt::failed(
			step,
			stencil_i18n::tr!(
				"daemon.remote_setup.run_ssh",
				error = stencil_i18n::Arg::display(&error),
			),
		)
	}
}

/// What `ssh`'s failure printing `stderr` means for `host`, and whether a
/// terminal would have let it through (only without one: `interactive`
/// says there was).
fn classify(stderr: &str, interactive: bool, host: &str) -> (String, bool) {
	let lower = stderr.to_ascii_lowercase();
	let has = |s: &str| lower.contains(s);
	if has("remote host identification has changed") {
		let error = format!(
			"{host}'s SSH host key changed since ssh last saw it; if that's expected, remove the old \
			 one with `ssh-keygen -R {host}` and try again"
		);
		(error, false)
	} else if has("host key verification failed") {
		if interactive {
			(format!("ssh couldn't verify {host}'s host key"), false)
		} else {
			(format!("ssh hasn't seen {host}'s host key yet and needs you to confirm it"), true)
		}
	} else if has("could not resolve hostname") {
		(format!("ssh can't find a host named {host}"), false)
	} else if has("connection refused") {
		(format!("{host} refused the SSH connection: is sshd running there, on that port?"), false)
	} else if has("timed out") {
		(format!("{host} didn't answer over SSH"), false)
	} else if has("too many authentication failures") {
		let error = format!(
			"{host} gave up before ssh offered the right key: name it with IdentityFile and \
			 IdentitiesOnly for {host} in ~/.ssh/config"
		);
		(error, false)
	} else if has("permission denied") {
		if !interactive && (has("password") || has("keyboard-interactive")) {
			(format!("{host} wants a password, which ssh asks for only in a terminal"), true)
		} else {
			let error = format!(
				"{host} didn't accept your SSH keys: add yours to ~/.ssh/authorized_keys there, or \
				 load it into ssh-agent"
			);
			(error, false)
		}
	} else {
		let error = last_line(stderr)
			.map_or_else(|| format!("ssh couldn't log in to {host}"), |line| format!("ssh: {line}"));
		(error, false)
	}
}

/// `tern remote setup DESTINATION`: the setup on the command line, `ssh`
/// asking on the terminal when there is one; adds the host to the hosts
/// list.
pub(in crate::daemon::remote) fn main(args: &[String]) -> ExitCode {
	let [destination] = args else {
		stencil_trace::errln!("{}", usage());
		return ExitCode::from(2);
	};
	let Some(known_hosts) = crate::daemon::remote::known_hosts_path() else {
		stencil_trace::errln!(
			"{}",
			stencil_i18n::tr!("daemon.remote_setup.setup_no_config_directory_pin_host",)
		);
		return ExitCode::FAILURE;
	};
	let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
	let options = SetupOptions { interactive, known_hosts };
	let (tx, woken) = flume::bounded(1);
	let setup = match Setup::start(destination, options, stencil_thread::Wake::Channel(tx)) {
		Ok(setup) => setup,
		Err(error) => {
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.remote_setup.setup",
					error = stencil_i18n::Arg::display(&error),
				)
			);
			return ExitCode::FAILURE;
		},
	};
	loop {
		let alive = woken.recv().is_ok();
		for event in setup.poll() {
			match event {
				SetupEvent::Step(step) => stencil_trace::outln!("{}…", step.describe()),
				SetupEvent::Note(note) => stencil_trace::outln!("  {note}"),
				// `ssh` asks on the terminal itself; only the tailnet's client asks
				// here.
				SetupEvent::Ask(_) => {},
				SetupEvent::Done(done) => return save(&done),
				SetupEvent::Failed { error, needs_terminal, .. } => {
					stencil_trace::errln!(
						"{}",
						stencil_i18n::tr!(
							"daemon.remote_setup.setup",
							error = stencil_i18n::Arg::display(&error),
						)
					);
					if needs_terminal {
						stencil_trace::errln!(
							"{}",
							stencil_i18n::tr!(
								"daemon.remote_setup.run_setup_terminal_where_ssh_ask",
								destination = stencil_i18n::Arg::display(&destination),
							)
						);
					}
					return ExitCode::FAILURE;
				},
			}
		}
		if !alive {
			stencil_trace::errln!("{}", stencil_i18n::tr!("daemon.remote_setup.setup_stopped"));
			return ExitCode::FAILURE;
		}
	}
}

/// Adds the host `done` set up to the hosts list under the name typed.
fn save(done: &SetupDone) -> ExitCode {
	let saved = crate::daemon::remote::add_host(&done.spec).and_then(|()| {
		if done.name == done.spec.to_string() {
			Ok(())
		} else {
			crate::daemon::remote::rename_host(&done.spec, Some(&done.name))
		}
	});
	if let Err(error) = saved {
		stencil_trace::errln!(
			"{}",
			stencil_i18n::tr!(
				"daemon.remote_setup.setup_save",
				spec = stencil_i18n::Arg::display(&done.spec),
				error = stencil_i18n::Arg::display(&error),
			)
		);
		return ExitCode::FAILURE;
	}
	stencil_trace::outln!(
		"{}",
		stencil_i18n::tr!(
			"daemon.remote_setup.added_hosts_open_window_check_doctor",
			name = stencil_i18n::Arg::display(&done.name),
			spec = stencil_i18n::Arg::display(&done.spec),
		)
	);
	ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn destinations_split_user_host_and_ssh_port() {
		let parse = |text| Destination::parse(text).map(|d| (d.target, d.host, d.port));
		assert_eq!(parse(" spark "), Ok((String::from("spark"), String::from("spark"), None)));
		assert_eq!(
			parse("ssh://can@spark.internal:2222"),
			Ok((String::from("can@spark.internal"), String::from("spark.internal"), Some(2222)))
		);
		assert_eq!(
			parse("me@[fe80::1]:22"),
			Ok((String::from("me@fe80::1"), String::from("fe80::1"), Some(22)))
		);
		assert_eq!(parse("fe80::1"), Ok((String::from("fe80::1"), String::from("fe80::1"), None)));
		assert!(parse("-oProxyCommand=x").is_err());
		assert!(parse("-x@host").is_err());
		assert!(parse("spark:0").is_err());
		assert!(parse("two words").is_err());
	}

	#[test]
	fn ssh_g_output_names_the_host_and_user() {
		let text = "user can\nhostname spark.internal\nport 22\nidentityfile ~/.ssh/id_ed25519\n";
		assert_eq!(Effective::parse(text), Effective {
			hostname: Some(String::from("spark.internal")),
			user:     Some(String::from("can")),
			proxied:  false,
		});
		assert!(!Effective::parse("hostname h\nproxycommand none\nproxyjump none\n").proxied);
		let orb =
			"hostname 127.0.0.1\nport 32222\nproxycommand '/Applications/OrbStack.app/x' ssh-proxy\n";
		assert!(Effective::parse(orb).proxied);
		assert!(Effective::parse("hostname 10.0.0.2\nproxyjump bastion\n").proxied);
	}

	#[test]
	fn ssh_failures_say_what_happened_and_whether_a_terminal_helps() {
		let batch = |text| classify(text, false, "spark");
		assert!(batch("Host key verification failed.\n").1);
		assert!(!classify("Host key verification failed.\n", true, "spark").1);
		assert!(batch("can@spark: Permission denied (publickey,password).\n").1);
		let (error, terminal) = batch("Warning: x\ncan@spark: Permission denied (publickey).\n");
		assert!(error.contains("didn't accept your SSH keys") && !terminal);
		let (error, terminal) =
			batch("ssh: Could not resolve hostname spark: nodename nor servname provided\n");
		assert!(error.contains("can't find a host named spark") && !terminal);
		assert!(
			batch("ssh: connect to host spark port 22: Connection refused\n")
				.0
				.contains("refused")
		);
		assert!(
			batch("ssh: connect to host spark port 22: Operation timed out\n")
				.0
				.contains("didn't answer")
		);
		let changed = "@@@@\n@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n";
		assert!(batch(changed).0.contains("ssh-keygen -R spark"));
		assert_eq!(
			batch("Warning: Permanently added 'x'\nssh: something odd\n").0,
			"ssh: something odd"
		);
	}
}
