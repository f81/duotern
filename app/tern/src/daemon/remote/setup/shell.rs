//! What runs a command on the host, the seam of a setup: the system's `ssh`
//! on a desktop ([`super::system`]), the tailnet's own SSH client
//! ([`super::tailnet`]). The flow ([`super::flow`]) knows nothing of which.

use std::{
	env, fmt, fs,
	io::{self, BufRead as _, BufReader, Read, Write},
	net::IpAddr,
	path::{Path, PathBuf},
	thread,
	time::{SystemTime, UNIX_EPOCH},
};

use super::{Halt, SetupStep};

/// How a command on the host ended: its exit status (`ssh`'s own failures
/// exit 255), none when a signal ended it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct End(pub(super) Option<i32>);

impl End {
	/// The exit status, unless a signal ended it.
	pub(super) const fn code(self) -> Option<i32> {
		self.0
	}

	/// Whether it exited with status 0.
	pub(super) const fn success(self) -> bool {
		matches!(self.0, Some(0))
	}
}

impl fmt::Display for End {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self.0 {
			Some(code) => write!(f, "exit status: {code}"),
			None => f.write_str("ended by a signal"),
		}
	}
}

/// A remote command's outcome.
pub(super) struct Ran {
	/// How it ended.
	pub(super) status: End,
	/// Its `@key=value` answers, in order.
	pub(super) pairs:  Vec<(String, String)>,
	/// What it (and the shell's client) printed on standard error.
	pub(super) stderr: String,
}

impl Ran {
	/// The last answer for `key`.
	pub(super) fn get(&self, key: &str) -> Option<&str> {
		self
			.pairs
			.iter()
			.rev()
			.find(|(k, _)| k == key)
			.map(|(_, v)| v.as_str())
	}
}

/// How the setup reaches the host: where its commands run, and what is
/// particular to getting to it.
pub(super) trait Shell {
	/// The host as the user named it, for messages.
	fn host(&self) -> &str;

	/// A private folder to stage an archive and probe in, removed with the
	/// shell.
	fn scratch(&self) -> &Path;

	/// Runs `remote` there without a terminal, feeding it `input`;
	/// `on_pair` hears each `@key=value` line as it comes. Canceling ends it.
	///
	/// # Errors
	/// It could not run (the step fails), or the setup was canceled.
	fn run(
		&self,
		step: SetupStep,
		remote: &str,
		input: Option<&mut (dyn Read + Send)>,
		on_pair: &mut dyn FnMut(&str, &str),
	) -> Result<Ran, Halt>;

	/// How the connection itself failed at `step` (a command that ended
	/// with status 255), `stderr` being what it printed.
	fn connection_failure(&self, step: SetupStep, stderr: &str) -> Halt;

	/// The first place UDP may reach the host: its name or address as the
	/// shell reaches it. `None` when something carries the shell there that
	/// makes that name no one's business here (a proxy).
	fn first(&self) -> Option<String>;

	/// The account the shell logs in as, when it knows one.
	fn user(&self) -> Option<String>;

	/// Whether this machine reaches `ip` over a private network the shell
	/// knows of, beside the interfaces it has.
	fn private(&self, _ip: IpAddr) -> bool {
		false
	}

	/// Whether a datagram to `ip` may be probed, and the way it takes saved,
	/// with the host it is meant for: not when the network it would go over
	/// is not the one the shell got to the host by, where `ip` may be
	/// another machine's.
	fn direct(&self, _ip: IpAddr) -> bool {
		true
	}
}

/// The most of a command's standard error kept: its last bytes.
const STDERR_KEEP: usize = 64 << 10;

/// The most of a command's standard output read: its answers are a few short
/// lines, and one that prints more is ended.
const STDOUT_LIMIT: u64 = 1 << 20;

/// Reads `source` to its end, keeping its last `keep` bytes.
fn tail(mut source: impl Read, keep: usize) -> Vec<u8> {
	let mut kept = Vec::new();
	let mut chunk = [0u8; 8192];
	loop {
		match source.read(&mut chunk) {
			Ok(0) => break,
			Ok(n) => {
				kept.extend_from_slice(&chunk[..n]);
				if kept.len() > 2 * keep {
					kept.drain(..kept.len() - keep);
				}
			},
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
			Err(_) => break,
		}
	}
	if kept.len() > keep {
		kept.drain(..kept.len() - keep);
	}
	kept
}

/// A command's `@key=value` answers, in order, and what it printed to standard
/// error.
pub(super) type Answers = (Vec<(String, String)>, String);

/// Feeds `input` to `stdin`, reads standard error (its last [`STDERR_KEEP`]
/// bytes are kept) and every `@key=value` line of `stdout`, each as it comes
/// to `on_pair`, until the command closes them. `None` for a command that
/// printed more than [`STDOUT_LIMIT`], which `end` ends: it would wait forever
/// for someone to read the rest.
pub(super) fn pump(
	stdin: Option<impl Write + Send>,
	stdout: Option<impl Read>,
	stderr: Option<impl Read + Send>,
	input: Option<&mut (dyn Read + Send)>,
	on_pair: &mut dyn FnMut(&str, &str),
	end: &dyn Fn(),
) -> Option<Answers> {
	let mut pairs = Vec::new();
	let mut flooded = false;
	let stderr = thread::scope(|scope| {
		if let (Some(mut sink), Some(source)) = (stdin, input) {
			let fed = stencil_thread::Builder::new("tern-setup-stdin", stencil_thread::Qos::User)
				.spawn_scoped(scope, move || {
					let _ = io::copy(source, &mut sink);
				});
			if let Err(error) = fed {
				tracing::warn!(%error, "cannot start the setup stdin feeder");
			}
		}
		let errors = stencil_thread::Builder::new("tern-setup-stderr", stencil_thread::Qos::User)
			.spawn_scoped(scope, move || {
				let bytes = stderr.map_or_default(|stderr| tail(stderr, STDERR_KEEP));
				String::from_utf8_lossy_owned(bytes)
			});
		if let Err(error) = &errors {
			tracing::warn!(%error, "cannot start the setup stderr reader");
		}
		if let Some(stdout) = stdout {
			// One byte beyond the limit tells output of exactly the limit from
			// more.
			let mut reader = BufReader::new(stdout.take(STDOUT_LIMIT + 1));
			let (mut line, mut seen) = (Vec::new(), 0);
			loop {
				line.clear();
				let Ok(read @ 1..) = reader.read_until(b'\n', &mut line) else {
					break;
				};
				seen += read as u64;
				if seen > STDOUT_LIMIT {
					flooded = true;
					end();
					break;
				}
				let text = String::from_utf8_lossy(&line);
				if let Some((key, value)) = text
					.trim_end_matches('\n')
					.trim_end_matches('\r')
					.strip_prefix('@')
					.and_then(|l| l.split_once('='))
				{
					on_pair(key, value);
					pairs.push((key.to_owned(), value.to_owned()));
				}
			}
		}
		errors
			.ok()
			.and_then(|errors| errors.join().ok())
			.unwrap_or_default()
	});
	(!flooded).then_some((pairs, stderr))
}

/// What `host` fails with at `step` for a command [`pump`] gave up on.
pub(super) fn flooded(step: SetupStep, host: &str) -> Halt {
	Halt::failed(
		step,
		stencil_i18n::tr!("daemon.remote_setup.flooded", host = stencil_i18n::Arg::display(&host)),
	)
}

/// A private temporary folder, removed when dropped: the control socket,
/// the master's log, a downloaded archive, the probe's empty
/// `known_hosts`.
#[derive(Debug)]
pub(super) struct Scratch(PathBuf);

impl Scratch {
	/// A new folder only this user can enter.
	pub(super) fn new() -> io::Result<Self> {
		let base = env::temp_dir();
		let stamp = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.map_or_default(|d| d.subsec_nanos());
		for attempt in 0..16u32 {
			let path =
				base.join(format!("tern-setup-{}-{}", std::process::id(), stamp.wrapping_add(attempt)));
			match stencil_os::fs::private_dirs().create(&path) {
				Ok(()) => return Ok(Self(path)),
				Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {},
				Err(error) => return Err(error),
			}
		}
		Err(io::Error::new(
			io::ErrorKind::AlreadyExists,
			stencil_i18n::tr!("daemon.remote_setup.no_free_temporary_folder_name",).into_owned(),
		))
	}

	/// The folder.
	pub(super) fn path(&self) -> &Path {
		&self.0
	}
}

impl Drop for Scratch {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

#[cfg(test)]
mod tests {
	use std::io::Cursor;

	use super::*;

	/// What `pump` makes of a command printing `stdout` and `stderr`, and how
	/// often it ended it.
	fn pumped(stdout: Vec<u8>, stderr: Vec<u8>) -> (Option<Answers>, usize) {
		let ended = std::cell::Cell::new(0);
		let answers = pump(
			None::<Vec<u8>>,
			Some(Cursor::new(stdout)),
			Some(Cursor::new(stderr)),
			None,
			&mut |_, _| {},
			&|| ended.set(ended.get() + 1),
		);
		(answers, ended.get())
	}

	#[test]
	fn a_flood_on_standard_error_keeps_only_its_last_bytes() {
		let mut flood = vec![b'x'; 5 * STDERR_KEEP + 123];
		flood.extend_from_slice(b"the end");
		let (answers, ended) = pumped(Vec::new(), flood);
		let (_, stderr) = answers.expect("answers");
		assert_eq!(stderr.len(), STDERR_KEEP);
		assert!(stderr.ends_with("xxxthe end"));
		assert_eq!(ended, 0, "it is read to its end");
	}

	#[test]
	fn a_command_that_prints_past_the_limit_is_ended() {
		let limit = usize::try_from(STDOUT_LIMIT).expect("a size");
		let mut out = b"@a=1\r\nnoise\n".to_vec();
		out.resize(limit - 8, b'z');
		out.extend_from_slice(b"\n@last=3");
		assert_eq!(out.len(), limit);
		let (answers, ended) = pumped(out.clone(), Vec::new());
		let pair = |key: &str, value: &str| (key.to_owned(), value.to_owned());
		assert_eq!(answers.expect("answers").0, [pair("a", "1"), pair("last", "3")]);
		assert_eq!(ended, 0);

		out.push(b'\n');
		assert_eq!(pumped(out, Vec::new()), (None, 1), "one byte more");
		let lines = "@a=b\n".repeat(limit / 2).into_bytes();
		assert_eq!(pumped(lines, b"why".to_vec()), (None, 1), "however short its lines");
	}
}
