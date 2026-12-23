//! The setup's flow: what runs on the host once a [`Shell`] reaches it.
//! Inspecting it, installing Tern, letting this device in and starting the
//! service, then choosing and pinning the way there, one implementation for
//! every shell.

use std::{
	fs::File,
	io::{Read, Write as _},
	net::{IpAddr, SocketAddr},
	path::Path,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	thread,
	time::{Duration, Instant},
};

use flume::RecvTimeoutError;
use sha2::{Digest as _, Sha256};
use stencil_encoding::hex;
use stencil_net::{Interfaces, pins::KnownHosts};

use super::{
	Halt, SetupDone, SetupEvent, SetupOptions, SetupStep, Shared,
	host::{HostKey, Report, Start},
	scripts::{
		INSPECT, INSTALL, SERVICE, WIN_INSPECT, WIN_INSTALL, WIN_SERVICE, bootstrap, encoded,
		ps_text, sh_text, win_receive,
	},
	shell::{Ran, Shell},
};
use crate::{
	builds,
	daemon::remote::{
		DEFAULT_PORT, HostSpec,
		client::{self, ConnectError, Options},
	},
};

/// How often a waiting probe looks at the cancel flag.
const TICK: Duration = Duration::from_millis(50);

/// How long one probe of the host's UDP port waits for an answer.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long probes go on while the host does not answer: a service just
/// started binds its port within moments.
const PROBE_LIMIT: Duration = Duration::from_secs(10);

/// The most bytes a Tern archive this machine downloads may have.
const ARCHIVE_LIMIT: u64 = 1 << 30;

/// The archive this machine sends, in the remote home until the install
/// script moves it.
const STAGED: &str = ".tern-setup.archive";

/// The install script's exit status when the host could not download the
/// archive (this machine then sends it).
const FETCH_FAILED: i32 = 3;

/// A checksummed Tern archive to install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Archive {
	/// Where the host (or this machine) downloads it.
	pub(super) url:    String,
	/// Its SHA-256, lowercase hex.
	pub(super) sha256: String,
}

/// The setup after logging in, step by step: reports each step and what it
/// found, as [`SetupEvent`]s.
///
/// # Errors
/// The step that failed, or [`Halt::Canceled`].
pub(super) fn run(
	shell: &dyn Shell,
	options: &SetupOptions,
	shared: &Shared,
	name: &str,
	emit: &mut dyn FnMut(SetupEvent),
) -> Result<SetupDone, Halt> {
	let flow = Flow { shell, shared };
	super::enter(SetupStep::Inspect, emit);
	let report = flow.inspect(emit)?;

	super::enter(SetupStep::Install, emit);
	let tern = flow.install(&report, emit)?;

	super::enter(SetupStep::Service, emit);
	let key = flow.serve(&report, &tern, emit)?;

	super::enter(SetupStep::Route, emit);
	let user = Some(report.user.clone())
		.filter(|u| !u.is_empty())
		.or_else(|| shell.user());
	let interfaces = Interfaces::current();
	let on_network = |ip: IpAddr| {
		shell.private(ip)
			|| interfaces
				.toward(SocketAddr::new(ip, DEFAULT_PORT))
				.is_some()
	};
	let candidates = candidates(shell.first(), &report.addrs, on_network)
		.into_iter()
		.filter(|host| {
			host
				.parse::<IpAddr>()
				.ok()
				.is_none_or(|ip| shell.direct(ip))
		})
		.map(|host| HostSpec { host, port: DEFAULT_PORT, user: user.clone() })
		.collect();
	let known = KnownHosts::at(&options.known_hosts);
	let spec = flow.route(candidates, user.as_deref(), key, &known, emit)?;
	Ok(SetupDone { spec, name: name.to_owned() })
}

/// A [`Shell`] and the cancel flag: what each step runs its commands with.
struct Flow<'a> {
	/// Where commands run.
	shell:  &'a dyn Shell,
	/// The cancel flag.
	shared: &'a Shared,
}

impl Flow<'_> {
	/// The host as the user named it.
	fn host(&self) -> &str {
		self.shell.host()
	}

	/// Runs `body` there with `/bin/sh`, `vars` set (quoted) first.
	fn script(
		&self,
		step: SetupStep,
		vars: &[(&str, &str)],
		body: &str,
		on_pair: &mut dyn FnMut(&str, &str),
	) -> Result<Ran, Halt> {
		let text = sh_text(vars, body);
		let mut bytes = text.as_bytes();
		self
			.shell
			.run(step, "/bin/sh -s", Some(&mut bytes), on_pair)
	}

	/// Runs `body` there with Windows PowerShell ([`ps_text`]).
	fn powershell(
		&self,
		step: SetupStep,
		vars: &[(&str, &str)],
		body: &str,
		on_pair: &mut dyn FnMut(&str, &str),
	) -> Result<Ran, Halt> {
		let text = ps_text(vars, body);
		let mut bytes = text.as_bytes();
		self
			.shell
			.run(step, &encoded(&bootstrap(bytes.len())), Some(&mut bytes), on_pair)
	}

	/// Runs the install script for `report`'s system with `vars`.
	fn installer(&self, report: &Report, vars: &[(&str, &str)]) -> Result<Ran, Halt> {
		let step = SetupStep::Install;
		if report.windows() {
			self.powershell(step, vars, WIN_INSTALL, &mut |_, _| {})
		} else {
			self.script(step, vars, INSTALL, &mut |_, _| {})
		}
	}

	/// How `step` failed when its command `ran` did not succeed: the
	/// script's own error with what was printed last, else `ssh`'s.
	fn failure(&self, step: SetupStep, ran: &Ran) -> Halt {
		let detail = last_line(&ran.stderr);
		let host = self.host();
		match (ran.get("error"), detail) {
			(Some(error), Some(detail)) => Halt::failed(step, format!("{host}: {error}: {detail}")),
			(Some(error), None) => Halt::failed(step, format!("{host}: {error}")),
			(None, _) if ran.status.code() == Some(255) => {
				self.shell.connection_failure(step, &ran.stderr)
			},
			(None, Some(detail)) => Halt::failed(step, format!("{host}: {detail}")),
			(None, None) => Halt::failed(
				step,
				stencil_i18n::tr!(
					"daemon.remote_setup.command_failed",
					host = stencil_i18n::Arg::display(&host),
					status = stencil_i18n::Arg::display(&ran.status),
				),
			),
		}
	}

	/// What the host is and has.
	fn inspect(&self, emit: &mut dyn FnMut(SetupEvent)) -> Result<Report, Halt> {
		let _span = tracing::debug_span!("remote_setup_inspect").entered();
		let step = SetupStep::Inspect;
		let mut ran = self.script(step, &[], INSPECT, &mut |_, _| {})?;
		let host = self.host();
		if on_windows(ran.get("os"), &ran.stderr) {
			ran = self.powershell(step, &[], WIN_INSPECT, &mut |_, _| {})?;
		} else if sh_never_ran(&ran) {
			// The shell printed nothing of ours in a wording `on_windows`
			// doesn't know (cmd.exe's path-not-found, a localized message):
			// try PowerShell, keeping the first failure if that fails too.
			let windows = self.powershell(step, &[], WIN_INSPECT, &mut |_, _| {})?;
			if windows.status.success() && windows.get("os").is_some() {
				ran = windows;
			}
		}
		if !ran.status.success() || ran.get("os").is_none() {
			return Err(self.failure(step, &ran));
		}
		let report = Report::parse(&ran.pairs);
		let system = format!("{} {}", report.os, report.arch);
		match (report.working(), &report.stale) {
			(Some((path, version)), _) => {
				emit(SetupEvent::Note(stencil_i18n::tr!(
					"daemon.remote_setup.message",
					host = stencil_i18n::Arg::display(&host),
					system = stencil_i18n::Arg::display(&system),
					version = stencil_i18n::Arg::display(&version),
					path = stencil_i18n::Arg::display(&path),
				)));
			},
			(None, Some(stale)) if report.windows() => emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.too_old_set_up_current_one",
				host = stencil_i18n::Arg::display(&host),
				system = stencil_i18n::Arg::display(&system),
				stale = stencil_i18n::Arg::display(&stale),
			))),
			(None, Some(stale)) if report.os == "Darwin" => emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.too_old_set_up_current_one_2",
				host = stencil_i18n::Arg::display(&host),
				system = stencil_i18n::Arg::display(&system),
				stale = stencil_i18n::Arg::display(&stale),
			))),
			(None, Some(stale)) => emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.too_old_set_up_stays_current",
				host = stencil_i18n::Arg::display(&host),
				system = stencil_i18n::Arg::display(&system),
				stale = stencil_i18n::Arg::display(&stale),
			))),
			(None, None) => emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.no_yet",
				host = stencil_i18n::Arg::display(&host),
				system = stencil_i18n::Arg::display(&system),
			))),
		}
		if report.working().is_none() {
			report.target().map_err(|e| Halt::failed(step, e))?;
		}
		Ok(report)
	}

	/// The `tern` to use there: the one that runs, else a fresh install's.
	fn install(&self, report: &Report, emit: &mut dyn FnMut(SetupEvent)) -> Result<String, Halt> {
		let _span = tracing::debug_span!("remote_setup_install").entered();
		let step = SetupStep::Install;
		let host = self.host();
		if let Some((path, version)) = report.working() {
			emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.has_already",
				host = stencil_i18n::Arg::display(&host),
				version = stencil_i18n::Arg::display(&version),
			)));
			return Ok(path.to_owned());
		}
		let target = report.target().map_err(|e| Halt::failed(step, e))?;
		let (build, label) = self.build(target)?;
		if let (Some(fetch), Some(hasher)) = (&report.fetch, &report.hasher) {
			emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.downloading",
				label = stencil_i18n::Arg::display(&label),
				host = stencil_i18n::Arg::display(&host),
			)));
			let vars = [
				("url", build.url.as_str()),
				("sum", &build.sha256),
				("fetch", fetch),
				("hasher", hasher),
			];
			let ran = self.installer(report, &vars)?;
			if ran.status.success() {
				return Ok(installed(&ran, emit));
			}
			if ran.status.code() != Some(FETCH_FAILED) {
				return Err(self.failure(step, &ran));
			}
			let why = last_line(&ran.stderr).unwrap_or("no answer");
			emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.download_sending_here",
				host = stencil_i18n::Arg::display(&host),
				why = stencil_i18n::Arg::display(&why),
			)));
		}
		emit(SetupEvent::Note(stencil_i18n::tr!(
			"daemon.remote_setup.downloading_2",
			label = stencil_i18n::Arg::display(&label),
		)));
		let name = if report.os == "Linux" {
			"tern.tar.gz"
		} else {
			"tern.zip"
		};
		let archive = self.shell.scratch().join(name);
		download(&build, &archive, self.shared)?;
		emit(SetupEvent::Note(stencil_i18n::tr!(
			"daemon.remote_setup.sending",
			host = stencil_i18n::Arg::display(&host),
		)));
		let mut file = File::open(&archive)
			.map_err(|e| Halt::failed(step, format!("{}: {e}", archive.display())))?;
		let send = if report.windows() {
			let len = file
				.metadata()
				.map_err(|e| Halt::failed(step, format!("{}: {e}", archive.display())))?
				.len();
			encoded(&win_receive(len))
		} else {
			format!("rm -f {STAGED}; cat > {STAGED}")
		};
		let ran = self
			.shell
			.run(step, &send, Some(&mut file), &mut |_, _| {})?;
		if !ran.status.success() {
			return Err(self.failure(step, &ran));
		}
		let hasher = report.hasher.as_deref().unwrap_or_default();
		let vars = [("url", ""), ("sum", build.sha256.as_str()), ("fetch", ""), ("hasher", hasher)];
		let ran = self.installer(report, &vars)?;
		if !ran.status.success() {
			return Err(self.failure(step, &ran));
		}
		Ok(installed(&ran, emit))
	}

	/// The archive to install for `target` and how to name it: the
	/// development override, else the build service's newest.
	fn build(&self, target: &str) -> Result<(Archive, String), Halt> {
		let step = SetupStep::Install;
		#[cfg(desktop)]
		if let Some(archive) = development(target) {
			return Ok((
				archive,
				stencil_i18n::tr!("daemon.remote_setup.development_build",).into_owned(),
			));
		}
		let host = self.host();
		let offer = builds::newest(target).map_err(|e| {
			Halt::failed(
				step,
				stencil_i18n::tr!(
					"daemon.remote_setup.get_s_build",
					target = stencil_i18n::Arg::display(&target),
					host = stencil_i18n::Arg::display(&host),
					e = stencil_i18n::Arg::display(&e),
				),
			)
		})?;
		self.shared.check()?;
		let label = format!("Tern {}", offer.release.label());
		Ok((Archive { url: offer.download, sha256: offer.sha256 }, label))
	}

	/// Lets this device's key in and starts the service; its host key,
	/// when this user may read it.
	fn serve(
		&self,
		report: &Report,
		tern: &str,
		emit: &mut dyn FnMut(SetupEvent),
	) -> Result<Option<HostKey>, Halt> {
		let _span = tracing::debug_span!("remote_setup_service").entered();
		let step = SetupStep::Service;
		let host = self.host();
		let key = crate::device::key(&stencil_secrets::secrets())
			.map_err(|e| Halt::failed(step, crate::device::unavailable(&e)))?;
		let line = crate::device::public_line(&key);
		let start = Start::plan(report);
		let linger = if report.linger { "yes" } else { "no" };
		let vars =
			[("key", line.as_str()), ("tern", tern), ("start", start.name()), ("linger", linger)];
		let mut on_pair = |key: &str, value: &str| match key {
			"authorized" => {
				emit(SetupEvent::Note(stencil_i18n::tr!(
					"daemon.remote_setup.let_device_s_key_into",
					host = stencil_i18n::Arg::display(&host),
				)));
			},
			"unauthorized" => emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.add_device_s_key_writable_add",
				value = stencil_i18n::Arg::display(&value),
				host = stencil_i18n::Arg::display(&host),
				line = stencil_i18n::Arg::display(&line),
			))),
			"warning" => emit(SetupEvent::Note(value.to_owned())),
			"linger" => emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.stops_s_service_when_you_log",
				host = stencil_i18n::Arg::display(&host),
			))),
			_ => {},
		};
		let ran = if report.windows() {
			self.powershell(step, &vars, WIN_SERVICE, &mut on_pair)?
		} else {
			self.script(step, &vars, SERVICE, &mut on_pair)?
		};
		if !ran.status.success() {
			return Err(self.failure(step, &ran));
		}
		// The script falls back to a detached service when systemd's user
		// manager won't answer even lingering.
		let started = ran.get("started").and_then(Start::named).unwrap_or(start);
		emit(SetupEvent::Note(match started {
			Start::Running => stencil_i18n::tr!(
				"daemon.remote_setup.s_service_runs_already",
				host = stencil_i18n::Arg::display(&host),
			),
			Start::System => match &report.stale {
				Some(stale) => format!(
					"{host} runs Tern's system service, and the tern at {stale} is older than setting \
					 up takes: the service keeps serving, and `sudo tern remote update` there brings \
					 it up to date; its access.toml says who may log in"
				),
				None => {
					format!("{host} runs Tern's system service: its access.toml says who may log in")
				},
			},
			Start::Systemd => format!("Started Tern's service on {host}"),
			Start::Launchd => format!(
				"Started Tern's service on {host} without a desktop login. To start it after an \
				 unattended reboot, run `tern remote install --user --at-boot` on the Mac, without \
				 sudo."
			),
			Start::Detached => format!(
				"Started `tern remote serve --user` on {host}; with no service manager there, it \
				 won't start again after a reboot"
			),
			Start::Windows => format!(
				"Started Tern's service on {host}; it starts again when you sign in to Windows there, \
				 whose firewall may keep UDP {DEFAULT_PORT} closed (Tern then reaches it through the \
				 relay)"
			),
		}));
		if let Some(json) = ran.get("hostkey") {
			return serde_json::from_str(json).map(Some).map_err(|_| {
				Halt::failed(
					step,
					stencil_i18n::tr!(
						"daemon.remote_setup.host_key_answered_something_else",
						host = stencil_i18n::Arg::display(&host),
					),
				)
			});
		}
		let why = ran.get("hostkey-error").unwrap_or_default();
		tracing::info!("remote setup: host key unreadable");
		emit(SetupEvent::Note(stencil_i18n::tr!(
			"daemon.remote_setup.s_host_key_isn_yours_read",
			host = stencil_i18n::Arg::display(&host),
			why = stencil_i18n::Arg::display(&why),
		)));
		Ok(None)
	}

	/// Picks the way there and pins `key` (when known) for it: the first of
	/// `candidates` whose UDP port answers with that key, else (pinned too)
	/// the key's endpoint id, as `user`, through the relay. Without a key the
	/// first that answers at all, pinning nothing.
	fn route(
		&self,
		candidates: Vec<HostSpec>,
		user: Option<&str>,
		key: Option<HostKey>,
		known: &KnownHosts,
		emit: &mut dyn FnMut(SetupEvent),
	) -> Result<HostSpec, Halt> {
		let _span =
			tracing::debug_span!("remote_setup_route", candidates = candidates.len()).entered();
		let step = SetupStep::Route;
		let host = self.host();
		let tried = candidates
			.iter()
			.map(|spec| spec.host.as_str())
			.collect::<Vec<_>>()
			.join(", ");
		let Some(key) = key else {
			return match self.reach(&candidates, None)? {
				Some(spec) => Ok(spec),
				None => Err(Halt::failed(
					step,
					stencil_i18n::tr!(
						"daemon.remote_setup.s_service_doesn_answer_udp_tried",
						host = stencil_i18n::Arg::display(&host),
						DEFAULT_PORT = stencil_i18n::Arg::display(&DEFAULT_PORT),
						tried = stencil_i18n::Arg::display(&tried),
					),
				)),
			};
		};
		let pin = |spec: &HostSpec| {
			known
				.trust(&spec.authority(), &key.fingerprint)
				.map_err(|e| {
					Halt::failed(
						step,
						stencil_i18n::tr!(
							"daemon.remote_setup.pin_s_key",
							host = stencil_i18n::Arg::display(&host),
							value_1 = stencil_i18n::Arg::display(&(known.path().display())),
							e = stencil_i18n::Arg::display(&e),
						),
					)
				})
		};
		let user = user.map_or_default(|u| format!("{u}@"));
		let by_id = format!("{user}{}", key.endpoint_id)
			.parse::<HostSpec>()
			.ok()
			.filter(|spec| {
				spec
					.endpoint_id()
					.is_some_and(|id| id.fingerprint() == key.fingerprint)
			})
			.ok_or_else(|| {
				Halt::failed(
					step,
					stencil_i18n::tr!(
						"daemon.remote_setup.reported_host_key_doesn_add_up",
						host = stencil_i18n::Arg::display(&host),
					),
				)
			})?;
		pin(&by_id)?;
		if let Some(direct) = self.reach(&candidates, Some(&key.fingerprint))? {
			pin(&direct)?;
			let over = direct
				.host
				.parse::<IpAddr>()
				.ok()
				.and_then(|ip| Interfaces::current().toward(SocketAddr::new(ip, direct.port)))
				.map_or_default(|network| format!(" over {network}"));
			emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.udp_reaches",
				DEFAULT_PORT = stencil_i18n::Arg::display(&DEFAULT_PORT),
				host = stencil_i18n::Arg::display(&host),
				host_2 = stencil_i18n::Arg::display(&direct.host),
				over = stencil_i18n::Arg::display(&over),
			)));
			return Ok(direct);
		}
		emit(SetupEvent::Note(if tried.is_empty() {
			format!("Tern reaches {host} through the relay")
		} else {
			format!(
				"UDP {DEFAULT_PORT} doesn't reach Tern's service on {host} (tried {tried}); Tern \
				 reaches it through the relay"
			)
		}));
		Ok(by_id)
	}

	/// The first of `candidates`, in their order, whose UDP port answers
	/// with `fingerprint` (with any key when `None`; an answer with another
	/// key never counts). Probes them all at once, with nothing pinned so
	/// each hangs up before a key is offered.
	fn reach(
		&self,
		candidates: &[HostSpec],
		fingerprint: Option<&str>,
	) -> Result<Option<HostSpec>, Halt> {
		let options = Options {
			known_hosts: self.shell.scratch().join("known_hosts"),
			timeout: PROBE_TIMEOUT,
			..Options::default()
		};
		let stop = Arc::new(AtomicBool::new(false));
		let (tx, rx) = flume::unbounded();
		for (at, spec) in candidates.iter().enumerate() {
			let (spec, options, flag, tx) =
				(spec.clone(), options.clone(), Arc::clone(&stop), tx.clone());
			let spawned = stencil_thread::Builder::new("tern-setup-probe", stencil_thread::Qos::User)
				.spawn(move || {
					let _ = tx.send((at, probe(&spec, &options, &flag)));
				});
			if let Err(error) = spawned {
				stop.store(true, Ordering::Relaxed);
				return Err(Halt::failed(
					SetupStep::Route,
					stencil_i18n::tr!(
						"daemon.remote_setup.probe_udp",
						error = stencil_i18n::Arg::display(&error),
					),
				));
			}
		}
		drop(tx);
		let mut answers: Vec<Option<Option<String>>> = vec![None; candidates.len()];
		let outcome = loop {
			if self.shared.canceled() {
				break Err(Halt::Canceled);
			}
			let closed = match rx.recv_timeout(TICK) {
				Ok((at, answer)) => {
					tracing::debug!(at, answered = answer.is_some(), "remote setup probe");
					answers[at] = Some(answer);
					false
				},
				Err(RecvTimeoutError::Timeout) => continue,
				Err(RecvTimeoutError::Disconnected) => true,
			};
			// The best answer so far counts once every better candidate has
			// answered otherwise or not at all.
			let mut pending = false;
			let mut chosen = None;
			for (at, answer) in answers.iter().enumerate() {
				match answer {
					None => {
						pending = true;
						break;
					},
					Some(Some(got)) if fingerprint.is_none_or(|want| want == got) => {
						chosen = Some(at);
						break;
					},
					Some(_) => {},
				}
			}
			if chosen.is_some() || !pending || closed {
				break Ok(chosen.and_then(|at| candidates.get(at).cloned()));
			}
		};
		stop.store(true, Ordering::Relaxed);
		outcome
	}
}

/// The development override of the archive for Send to cloud's Linux
/// architectures (`TERN_CLOUD_BUILD_URL_*` and its checksum), when both are
/// set.
#[cfg(desktop)]
fn development(target: &str) -> Option<Archive> {
	use crate::cloud::job::{
		BUILD_SHA256_ARM64_ENV, BUILD_SHA256_X86_64_ENV, BUILD_URL_ARM64_ENV, BUILD_URL_X86_64_ENV,
		overridden,
	};
	let (url, sha) = match target {
		"linux-x86_64" => (BUILD_URL_X86_64_ENV, BUILD_SHA256_X86_64_ENV),
		"linux-arm64" => (BUILD_URL_ARM64_ENV, BUILD_SHA256_ARM64_ENV),
		_ => return None,
	};
	overridden(std::env::var(url).ok(), std::env::var(sha).ok())
		.map(|build| Archive { url: build.url, sha256: build.sha256 })
}

/// The most host addresses probed for UDP besides the one the shell names.
const MAX_ADDRESSES: usize = 6;

/// Where UDP may reach the host, best first: the address or name the shell
/// reaches it at (`first`; none when a proxy carries the shell there, the
/// name is then the proxy's business, often a local port), then the host's
/// own addresses ([`ranked`], `on_network` saying which this machine
/// reaches over a private network).
fn candidates(
	first: Option<String>,
	addrs: &[IpAddr],
	on_network: impl Fn(IpAddr) -> bool,
) -> Vec<String> {
	let mut out: Vec<String> = first.into_iter().collect();
	for addr in ranked(addrs, on_network).into_iter().take(MAX_ADDRESSES) {
		let addr = addr.to_string();
		if !out.contains(&addr) {
			out.push(addr);
		}
	}
	out
}

/// `addrs` worth probing, best first: those `on_network` says this machine
/// reaches over a private network (Tailscale, Cloudflare Mesh), then
/// private ones (RFC 1918, unique local), then the rest; IPv4 before IPv6
/// in each, else in the order given. Loopback, link-local, unspecified and
/// multicast addresses reach nothing from here.
fn ranked(addrs: &[IpAddr], on_network: impl Fn(IpAddr) -> bool) -> Vec<IpAddr> {
	let rank = |addr: &IpAddr| match addr {
		_ if on_network(*addr) => u8::from(addr.is_ipv6()),
		IpAddr::V4(v4) if v4.is_private() => 2,
		IpAddr::V6(v6) if v6.segments()[0] & 0xfe00 == 0xfc00 => 3,
		IpAddr::V4(_) => 4,
		IpAddr::V6(_) => 5,
	};
	let useless = |addr: &IpAddr| {
		addr.is_loopback()
			|| addr.is_unspecified()
			|| addr.is_multicast()
			|| match addr {
				IpAddr::V4(v4) => v4.is_link_local(),
				IpAddr::V6(v6) => v6.segments()[0] & 0xffc0 == 0xfe80,
			}
	};
	let mut out: Vec<IpAddr> = Vec::new();
	for addr in addrs.iter().filter(|a| !useless(a)) {
		if !out.contains(addr) {
			out.push(*addr);
		}
	}
	out.sort_by_key(rank);
	out
}

/// The fingerprint the service at `spec` presents over UDP, probing with
/// nothing pinned until it answers, [`PROBE_LIMIT`] passes or `stop` is
/// set; `None` without an answer.
fn probe(spec: &HostSpec, options: &Options, stop: &AtomicBool) -> Option<String> {
	let deadline = Instant::now() + PROBE_LIMIT;
	loop {
		match client::probe(spec, options) {
			Err(ConnectError::UnknownHost { fingerprint }) => return Some(fingerprint),
			Err(ConnectError::Unreachable(_))
				if Instant::now() < deadline && !stop.load(Ordering::Relaxed) =>
			{
				thread::sleep(Duration::from_millis(500));
			},
			Err(error) => {
				tracing::debug!(%error, "remote setup probe got no key");
				return None;
			},
			// Nothing is pinned, so nothing logs in.
			Ok(_) => return None,
		}
	}
}

/// The `tern` the install script reported (`ran`), saying which.
fn installed(ran: &Ran, emit: &mut dyn FnMut(SetupEvent)) -> String {
	let path = ran.get("tern").unwrap_or("~/.local/bin/tern").to_owned();
	let version = ran.get("version").and_then(|v| v.strip_prefix("tern "));
	emit(SetupEvent::Note(match version {
		Some(version) => format!("Installed Tern {} as {path}", version.trim()),
		None => format!("Installed Tern as {path}"),
	}));
	path
}

/// Downloads `build` to `to` here, checking its SHA-256 and the cancel
/// flag.
fn download(build: &Archive, to: &Path, shared: &Shared) -> Result<(), Halt> {
	let _span = tracing::debug_span!("remote_setup_download").entered();
	let fail = |error: String| Halt::failed(SetupStep::Install, error);
	let mut response = crate::http::agent(None)
		.get(&build.url)
		.call()
		.map_err(|e| {
			fail(
				stencil_i18n::tr!("daemon.remote_setup.download", e = stencil_i18n::Arg::display(&e),),
			)
		})?;
	let status = response.status().as_u16();
	if status != 200 {
		return Err(fail(stencil_i18n::tr!(
			"daemon.remote_setup.s_download_answered",
			status = stencil_i18n::Arg::display(&status),
		)));
	}
	let mut reader = response
		.body_mut()
		.with_config()
		.limit(ARCHIVE_LIMIT)
		.reader();
	let mut out = File::create(to).map_err(|e| fail(format!("{}: {e}", to.display())))?;
	let mut hasher = Sha256::new();
	let mut buf = vec![0; 256 * 1024];
	loop {
		shared.check()?;
		let n = reader.read(&mut buf).map_err(|e| {
			fail(stencil_i18n::tr!(
				"daemon.remote_setup.s_download_broke_off",
				e = stencil_i18n::Arg::display(&e),
			))
		})?;
		if n == 0 {
			break;
		}
		hasher.update(&buf[..n]);
		out.write_all(&buf[..n])
			.map_err(|e| fail(format!("{}: {e}", to.display())))?;
	}
	if hex::encode(&hasher.finalize()) != build.sha256 {
		return Err(fail(
			stencil_i18n::tr!("daemon.remote_setup.downloaded_doesn_match_checksum",).into_owned(),
		));
	}
	Ok(())
}

/// The last line of `text` worth showing: trimmed, not empty, not one of
/// `ssh`'s warnings, without `ssh: `.
pub(super) fn last_line(text: &str) -> Option<&str> {
	text
		.lines()
		.map(str::trim)
		.rfind(|line| !line.is_empty() && !line.starts_with("Warning:"))
		.map(|line| line.strip_prefix("ssh: ").unwrap_or(line))
}

/// Whether the host runs Windows, so the Windows scripts set it up: by its
/// `uname -s` (`os`: Git Bash, MSYS2 or Cygwin as the SSH server's shell)
/// or by what its shell printed (`stderr`): Microsoft's OpenSSH runs
/// commands in `cmd.exe` or PowerShell, which have no `/bin/sh`.
fn on_windows(os: Option<&str>, stderr: &str) -> bool {
	let lower = stderr.to_ascii_lowercase();
	os.is_some_and(|os| {
		["MINGW", "MSYS", "CYGWIN", "Windows_NT"]
			.iter()
			.any(|name| os.starts_with(name))
	}) || [
		// cmd.exe
		"is not recognized as an internal or external command",
		// Windows PowerShell, then PowerShell 7
		"is not recognized as the name of a cmdlet",
		"is not recognized as a name of a cmdlet",
	]
	.iter()
	.any(|said| lower.contains(said))
}

/// Whether `/bin/sh -s` never ran [`INSPECT`]: it failed without printing a
/// single `@key=value` line, and not with `ssh`'s own exit code 255.
fn sh_never_ran(ran: &Ran) -> bool {
	!ran.status.success() && ran.pairs.is_empty() && ran.status.code() != Some(255)
}

#[cfg(test)]
mod tests {
	use std::{collections::VecDeque, path::Path};

	use parking_lot::Mutex;

	use super::*;
	use crate::daemon::remote::setup::{host::tests::report, scripts::WIN_PRELUDE, shell::End};

	/// A shell that answers commands from a script, noting each command and
	/// the text fed to it.
	struct Scripted {
		/// What each command in turn answers.
		replies: Mutex<VecDeque<Ran>>,
		/// The commands run and what they were fed.
		sent:    Mutex<Vec<(String, String)>>,
		/// Where UDP may reach the host first.
		first:   Option<String>,
		/// Whether any address may be probed and saved.
		direct:  bool,
	}

	impl Scripted {
		/// A shell answering with `replies`, in order.
		fn new(replies: Vec<Ran>) -> Self {
			Self {
				replies: Mutex::new(replies.into()),
				sent:    Mutex::new(Vec::new()),
				first:   Some(String::from("100.97.1.2")),
				direct:  true,
			}
		}

		/// The commands run so far.
		fn commands(&self) -> Vec<String> {
			self.sent.lock().iter().map(|(c, _)| c.clone()).collect()
		}
	}

	impl Shell for Scripted {
		fn host(&self) -> &str {
			"spark"
		}

		fn scratch(&self) -> &Path {
			Path::new("/nonexistent")
		}

		fn run(
			&self,
			_step: SetupStep,
			remote: &str,
			input: Option<&mut (dyn Read + Send)>,
			on_pair: &mut dyn FnMut(&str, &str),
		) -> Result<Ran, Halt> {
			let mut fed = String::new();
			if let Some(input) = input {
				input.read_to_string(&mut fed).expect("text");
			}
			self.sent.lock().push((remote.to_owned(), fed));
			let reply = self.replies.lock().pop_front().expect("a scripted reply");
			for (key, value) in &reply.pairs {
				on_pair(key, value);
			}
			Ok(reply)
		}

		fn connection_failure(&self, step: SetupStep, stderr: &str) -> Halt {
			Halt::failed(step, format!("no connection: {}", stderr.trim()))
		}

		fn first(&self) -> Option<String> {
			self.first.clone()
		}

		fn user(&self) -> Option<String> {
			Some(String::from("can"))
		}

		fn direct(&self, _ip: IpAddr) -> bool {
			self.direct
		}
	}

	/// A command that ended with `code`, `answers` its `@key=value` lines
	/// and `stderr` what it printed on standard error.
	fn ended(code: i32, answers: &str, stderr: &str) -> Ran {
		let pairs = answers
			.lines()
			.filter_map(|line| line.strip_prefix('@')?.split_once('='))
			.map(|(k, v)| (k.to_owned(), v.to_owned()))
			.collect();
		Ran { status: End(Some(code)), pairs, stderr: stderr.to_owned() }
	}

	/// The notes a step reported.
	fn notes(events: &[SetupEvent]) -> Vec<&str> {
		events
			.iter()
			.filter_map(|event| match event {
				SetupEvent::Note(note) => Some(note.as_str()),
				_ => None,
			})
			.collect()
	}

	/// Runs `step` of a flow over `shell` with its events.
	fn with<T>(
		shell: &Scripted,
		step: impl FnOnce(&Flow<'_>, &mut dyn FnMut(SetupEvent)) -> Result<T, Halt>,
	) -> (Result<T, Halt>, Vec<SetupEvent>) {
		let shared = Shared::default();
		let flow = Flow { shell, shared: &shared };
		let mut events = Vec::new();
		let outcome = step(&flow, &mut |event| events.push(event));
		(outcome, events)
	}

	/// What a failed step says.
	fn said(outcome: Result<impl std::fmt::Debug, Halt>) -> String {
		match outcome {
			Err(Halt::Failed { error, .. }) => error,
			_ => panic!("expected a failed step"),
		}
	}

	const LINUX_WITH_TERN: &str = "@os=Linux\n@arch=x86_64\n@libc=gnu\n@user=can\n@tern=/home/can/.\
	                               local/bin/tern\n@version=tern 0.5.1 (abc1234)\n@service=user\n";

	#[test]
	fn inspecting_runs_the_script_through_sh_and_reads_what_it_found() {
		let shell = Scripted::new(vec![ended(0, LINUX_WITH_TERN, "")]);
		let (report, events) = with(&shell, |flow, emit| flow.inspect(emit));
		let report = report.ok().expect("a report");
		assert_eq!(shell.commands(), ["/bin/sh -s"]);
		assert_eq!(shell.sent.lock()[0].1, INSPECT);
		assert_eq!(report.working(), Some(("/home/can/.local/bin/tern", "0.5.1 (abc1234)")));
		assert_eq!(notes(&events).len(), 1);
		assert!(notes(&events)[0].contains("Linux x86_64"));
	}

	#[test]
	fn a_windows_host_is_inspected_again_with_powershell() {
		let cmd = "'/bin/sh' is not recognized as an internal or external command,\r\noperable \
		           program or batch file.\r\n";
		let shell = Scripted::new(vec![
			ended(1, "", cmd),
			ended(0, "@os=Windows\n@arch=amd64\n@user=can\n@service=none\n", ""),
		]);
		let (report, _) = with(&shell, |flow, emit| flow.inspect(emit));
		let report = report.ok().expect("a report");
		assert!(report.windows());
		let commands = shell.commands();
		assert_eq!(commands[0], "/bin/sh -s");
		assert!(commands[1].starts_with("powershell -NoProfile -NonInteractive"));
		let fed = shell.sent.lock()[1].1.clone();
		assert!(fed.starts_with(WIN_PRELUDE) && fed.ends_with(WIN_INSPECT));
	}

	#[test]
	fn a_shell_that_never_ran_sh_gets_powershell_but_a_lost_connection_does_not() {
		let silent = ended(1, "", "The system cannot find the path specified.\r\n");
		let shell =
			Scripted::new(vec![silent, ended(0, "@os=Windows\n@arch=arm64\n@service=none\n", "")]);
		let (report, _) = with(&shell, |flow, emit| flow.inspect(emit));
		assert!(report.ok().expect("a report").windows());
		assert!(sh_never_ran(&ended(1, "", "")));
		assert!(!sh_never_ran(&ended(255, "", "")));
		assert!(!sh_never_ran(&ended(1, "@os=Linux\n", "")));
		let lost = Scripted::new(vec![ended(255, "", "Permission denied (publickey).\n")]);
		let (report, _) = with(&lost, |flow, emit| flow.inspect(emit));
		assert_eq!(said(report), "no connection: Permission denied (publickey).");
		assert_eq!(lost.commands().len(), 1);
	}

	#[test]
	fn a_tern_that_is_there_is_used_without_installing() {
		let shell = Scripted::new(Vec::new());
		let found = report(LINUX_WITH_TERN);
		let (tern, events) = with(&shell, |flow, emit| flow.install(&found, emit));
		assert_eq!(tern.ok().as_deref(), Some("/home/can/.local/bin/tern"));
		assert!(shell.commands().is_empty());
		assert!(notes(&events)[0].contains("spark") && notes(&events)[0].contains("0.5.1"));
	}

	#[test]
	fn the_service_step_lets_this_device_in_and_reads_the_host_key() {
		let key = r#"{"endpoint_id":"abc","fingerprint":"SHA256:xyz"}"#;
		let answers = format!("@authorized=1\n@started=running\n@hostkey={key}\n");
		let shell = Scripted::new(vec![ended(0, &answers, "")]);
		let found = report(LINUX_WITH_TERN);
		let (served, events) =
			with(&shell, |flow, emit| flow.serve(&found, "/home/can/.local/bin/tern", emit));
		let host_key = served.ok().flatten().expect("a host key");
		assert_eq!(host_key, HostKey {
			endpoint_id: String::from("abc"),
			fingerprint: String::from("SHA256:xyz"),
		});
		let fed = shell.sent.lock()[0].1.clone();
		assert!(
			fed.contains("tern='/home/can/.local/bin/tern'\n") && fed.contains("start='running'\n")
		);
		assert!(fed.contains("key='ssh-ed25519 ") && fed.ends_with(SERVICE));
		let notes = notes(&events);
		assert!(notes[0].contains("spark") && notes.iter().any(|n| n.contains("already")));
	}

	#[test]
	fn a_host_key_only_root_may_read_is_not_pinned() {
		let shell =
			Scripted::new(vec![ended(0, "@started=system\n@hostkey-error=permission denied\n", "")]);
		let found = report("@os=Linux\n@service=system\n@systemd=1\n");
		let (served, events) = with(&shell, |flow, emit| flow.serve(&found, "tern", emit));
		assert_eq!(served.ok(), Some(None));
		assert!(
			notes(&events)
				.iter()
				.any(|n| n.contains("permission denied"))
		);
	}

	#[test]
	fn a_failed_command_says_the_scripts_error_or_what_the_connection_lost() {
		let shell = Scripted::new(Vec::new());
		let shared = Shared::default();
		let flow = Flow { shell: &shell, shared: &shared };
		let step = SetupStep::Install;
		let halt = |ran: Ran| said(Err::<(), _>(flow.failure(step, &ran)));
		assert_eq!(
			halt(ended(1, "@error=no space\n", "write failed\n")),
			"spark: no space: write failed"
		);
		assert_eq!(halt(ended(1, "", "boom\n")), "spark: boom");
		assert_eq!(halt(ended(255, "", "Connection reset\n")), "no connection: Connection reset");
		assert_eq!(halt(ended(7, "", "")), "A command on spark failed (exit status: 7)");
	}

	#[test]
	fn a_host_whose_addresses_may_be_another_machines_is_saved_by_its_endpoint_id_alone() {
		let id = crate::daemon::remote::EndpointId::from_seed(&[3; 32]);
		let key = format!(r#"{{"endpoint_id":"{id}","fingerprint":"{}"}}"#, id.fingerprint());
		let inspected = format!("{LINUX_WITH_TERN}@addr=192.168.1.20\n@addr=100.97.1.2\n");
		let mut shell = Scripted::new(vec![
			ended(0, &inspected, ""),
			ended(0, &format!("@started=running\n@hostkey={key}\n"), ""),
		]);
		// No network the shell reached the host by has any of its addresses.
		shell.direct = false;
		let dir = tempfile::tempdir().expect("tmp");
		let options =
			SetupOptions { interactive: false, known_hosts: dir.path().join("known_hosts") };
		let shared = Shared::default();
		let done = run(&shell, &options, &shared, "spark", &mut |_| {})
			.ok()
			.expect("done");
		assert_eq!(done.spec.endpoint_id(), Some(id));
		assert_eq!(done.spec.user.as_deref(), Some("can"));
		let pinned = KnownHosts::at(&options.known_hosts).entries();
		assert_eq!(pinned, [(id.to_string(), id.fingerprint())]);
	}

	#[test]
	fn udp_candidates_start_where_the_shell_reaches_the_host_and_rank_its_addresses() {
		let addrs = report(
			"@addr=192.168.1.20\n@addr=127.0.0.1\n@addr=fe80::1%en0\n@addr=203.0.113.9\n@addr=fd7a:\
			 115c:a1e0::5\n@addr=100.101.102.103\n@addr=fd00::7\n@addr=169.254.3.3\n@addr=nonsense\n@\
			 addr=100.70.0.9\n",
		)
		.addrs;
		// This machine reaches two of them over a private network; the other
		// CGNAT address is just another address.
		let on_network = |ip: IpAddr| {
			["100.101.102.103", "fd7a:115c:a1e0::5"]
				.iter()
				.any(|a| a.parse::<IpAddr>() == Ok(ip))
		};
		assert_eq!(candidates(Some(String::from("spark.internal")), &addrs, on_network), [
			"spark.internal",
			"100.101.102.103",
			"fd7a:115c:a1e0::5",
			"192.168.1.20",
			"fd00::7",
			"203.0.113.9",
			"100.70.0.9"
		]);
		// A proxy carries the shell: its name is no address of the host.
		assert_eq!(candidates(None, &addrs[..1], on_network), ["192.168.1.20"]);
		// The tailnet address the shell reached is not probed twice.
		let tailnet = vec!["100.97.1.2".parse::<IpAddr>().unwrap()];
		assert_eq!(candidates(Some(String::from("100.97.1.2")), &tailnet, |_| true), ["100.97.1.2"]);
		assert_eq!(candidates(Some(String::from("spark")), &[], on_network), ["spark"]);
	}

	#[test]
	fn windows_hosts_are_told_by_their_shell_or_uname() {
		let cmd = "'/bin/sh' is not recognized as an internal or external command,\r\noperable \
		           program or batch file.\r\n";
		assert!(on_windows(None, cmd));
		let powershell = "/bin/sh : The term '/bin/sh' is not recognized as the name of a cmdlet, \
		                  function, script file, or operable program.\r\n";
		assert!(on_windows(None, powershell));
		let pwsh = "The term '/bin/sh' is not recognized as a name of a cmdlet, function, script \
		            file, or executable program.\r\n";
		assert!(on_windows(None, pwsh));
		assert!(on_windows(Some("MINGW64_NT-10.0-22631"), ""));
		assert!(on_windows(Some("CYGWIN_NT-10.0"), ""));
		assert!(on_windows(Some("Windows_NT"), ""));
		assert!(!on_windows(Some("Linux"), ""));
		assert!(!on_windows(None, "sh: 1: uname: not found\n"));
	}
}
