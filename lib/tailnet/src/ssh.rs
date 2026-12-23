//! Commands on another computer of the tailnet, over SSH through the node.
//!
//! A login ([`Tailnet::ssh`], then [`Ssh::login`]) tries Tailscale SSH (no
//! credentials), the key, keyboard-interactive and a password, and asks the
//! user what it lacks through the closure it was given. A logged-in [`Ssh`]
//! runs commands without a terminal ([`Ssh::run`]), several at once, each
//! with pipes for its streams.

use std::{
	ffi::{c_char, c_int, c_void},
	io::{self, PipeReader, PipeWriter},
	net::{IpAddr, SocketAddr},
	panic::{AssertUnwindSafe, catch_unwind},
	ptr,
	sync::Arc,
	thread::JoinHandle,
	time::Duration,
};

use flume::Sender;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::json;
use stencil_i18n::tr;
use stencil_thread::{Builder, Qos};

use crate::{
	Error, Tailnet,
	ffi::{self, Failure},
};

/// Where and how to log in.
#[derive(Clone, Debug)]
pub struct SshLogin {
	/// The computer's tailnet address.
	pub host:      IpAddr,
	/// Its SSH port.
	pub port:      u16,
	/// The account to log in as.
	pub user:      String,
	/// An OpenSSH private key (PEM) to offer, if there is one.
	pub key:       Option<String>,
	/// The host keys the tailnet vouches for (`authorized_keys` lines, as
	/// Tailscale SSH servers publish them); with none, any host key is
	/// taken, because the tailnet already proved which machine the address
	/// is.
	pub host_keys: Vec<String>,
	/// How long reaching the computer may take; the questions are not
	/// bounded by it.
	pub timeout:   Duration,
}

/// What a login needs from the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
	/// The password of `user`; `retry`: the last one was not taken. No
	/// answer gives the login up.
	Password {
		/// The account.
		user:  String,
		/// Whether a password was refused already.
		retry: bool,
	},
	/// What the server asks of the user in its own words (a verification
	/// code); `echo`: the answer may be shown as typed. No answer gives the
	/// login up.
	Prompt {
		/// The server's prompt.
		text: String,
		/// Whether typing may be shown.
		echo: bool,
	},
	/// Tailscale lets the user in once they confirmed at `url`: the login
	/// goes on by itself after that, and the answer is ignored.
	Browse {
		/// The page to confirm on.
		url: String,
	},
}

/// A question as the library words it: `{"kind", "user", "retry", "text",
/// "echo", "url"}`, of which each kind uses some.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Question {
	/// `password`, `prompt` or `browse`.
	kind:  String,
	/// The account of a `password`.
	user:  String,
	/// Whether the `password` was refused before.
	retry: bool,
	/// A `prompt`'s text.
	text:  String,
	/// Whether a `prompt`'s answer may be shown.
	echo:  bool,
	/// A `browse`'s page.
	url:   String,
}

impl Question {
	/// The question as an [`Ask`], or `None` for a kind this build does not
	/// know.
	fn into_ask(self) -> Option<Ask> {
		match self.kind.as_str() {
			"password" => Some(Ask::Password { user: self.user, retry: self.retry }),
			"prompt" => Some(Ask::Prompt { text: self.text, echo: self.echo }),
			"browse" => Some(Ask::Browse { url: self.url }),
			kind => {
				tracing::warn!(kind, "unknown tailnet SSH question");
				None
			},
		}
	}
}

/// What ends a wait for an answer.
enum Reply {
	/// The closure answered.
	Answer(Option<String>),
	/// The login was closed.
	Closed,
}

/// Which question the login waits on, and whether it may still ask.
#[derive(Default)]
struct Waiting {
	/// The login was closed: nothing is asked any more.
	closed:   bool,
	/// Releases the question being waited on.
	question: Option<Sender<Reply>>,
}

/// The user's side of a login's questions.
pub struct Asking {
	/// The closure the user gave.
	ask:     Arc<dyn Fn(Ask) -> Option<String> + Send + Sync>,
	/// What the login waits on.
	waiting: Mutex<Waiting>,
}

impl Asking {
	/// Puts `question` to the user and waits for the answer: `None` gives
	/// the login up.
	///
	/// The closure runs on a thread of its own, so that [`Asking::release`]
	/// can end the wait whatever the closure does. A closed login drops
	/// whatever answer comes late. A [`Ask::Browse`] is not waited for.
	fn put(&self, question: Ask) -> Option<String> {
		let browse = matches!(question, Ask::Browse { .. });
		let (reply, replies) = flume::unbounded();
		{
			let mut waiting = self.waiting.lock();
			if waiting.closed {
				return None;
			}
			if !browse {
				waiting.question = Some(reply.clone());
			}
		}
		let ask = Arc::clone(&self.ask);
		let started = Builder::new("tailnet-ask", Qos::User).spawn(move || {
			let answer = catch_unwind(AssertUnwindSafe(|| ask(question))).unwrap_or(None);
			// Nobody listens once the login closed or a browse went on: the
			// answer is dropped.
			let _ = reply.send(Reply::Answer(answer));
		});
		if let Err(error) = started {
			tracing::warn!(%error, "cannot start a thread for a tailnet SSH question");
			self.waiting.lock().question = None;
			return None;
		}
		if browse {
			return None;
		}
		let reply = replies.recv();
		self.waiting.lock().question = None;
		match reply {
			Ok(Reply::Answer(answer)) => answer,
			Ok(Reply::Closed) | Err(_) => None,
		}
	}

	/// Whether [`Asking::release`] ran: the login was closed.
	fn is_closed(&self) -> bool {
		self.waiting.lock().closed
	}

	/// Closes the login's questions: the one waited on ends without an
	/// answer, and none is asked again.
	pub fn release(&self) {
		let question = {
			let mut waiting = self.waiting.lock();
			waiting.closed = true;
			waiting.question.take()
		};
		if let Some(question) = question {
			let _ = question.send(Reply::Closed);
		}
	}
}

/// The library asks a question: the answer, malloc'd, or NULL to give up.
unsafe extern "C" fn ask_callback(ctx: *mut c_void, json: *const c_char) -> *mut c_char {
	ffi::guard(|| {
		// SAFETY: the context is the one `Tailnet::ssh` lent, which stays
		// until `stn_ssh_close` returned, and the library asks only before
		// that.
		let asking = unsafe { ffi::borrow::<Asking>(ctx) };
		// SAFETY: the library passes a NUL-terminated string, valid for the
		// call.
		let json = unsafe { ffi::text_of(json) }?;
		let question = serde_json::from_str::<Question>(&json)
			.inspect_err(|error| tracing::warn!(%error, "malformed tailnet SSH question"))
			.ok()?
			.into_ask()?;
		Some(ffi::malloc_text(&asking.put(question)?))
	})
	.flatten()
	.unwrap_or(ptr::null_mut())
}

impl Tailnet {
	/// A login to the computer `login` names, through this node; nothing
	/// happens before [`Ssh::login`].
	///
	/// `ask` is called when the login needs the user, once at a time, on a
	/// thread of its own, and may block for as long as the user takes. Its
	/// answer is the text itself; `None` gives the login up. When the login
	/// closes ([`Ssh::close`], or the [`Ssh`] dropped) while a question
	/// waits, the login stops waiting at once and drops the answer that
	/// comes later; the closure has no other way to learn of it, so one that
	/// blocks must also end its wait when its owner stops asking (wait on a
	/// channel whose sender the owner drops, say), or its thread stays.
	///
	/// # Errors
	/// [`Error::NotRunning`] while the node is not up.
	pub fn ssh(
		self: &Arc<Self>,
		login: SshLogin,
		ask: impl Fn(Ask) -> Option<String> + Send + Sync + 'static,
	) -> Result<Ssh, Error> {
		let config = json!({
			"address": SocketAddr::new(login.host, login.port).to_string(),
			"user": login.user,
			"key": login.key.unwrap_or_default(),
			"host_keys": login.host_keys,
			"timeout_ms": login.timeout.as_millis().min(i64::MAX as u128) as i64,
		});
		let config = ffi::c_string(&config.to_string())?;
		let asking = Arc::new(Asking { ask: Arc::new(ask), waiting: Mutex::default() });
		let mut failure = Failure::new(self.api);
		// SAFETY: the node handle is the open node's; the configuration is
		// NUL-terminated and valid through the call; `ask_callback` has the
		// type `stn_ask_fn` and its context is lent until `stn_ssh_close`
		// returned (`Ssh`'s drop) or the call failed; the error slot lives
		// through the call.
		let handle = unsafe {
			(self.api.ssh_new)(
				self.node,
				config.as_ptr(),
				ask_callback,
				ffi::lend(&asking),
				failure.slot(),
			)
		};
		let handle = failure.handle(handle).inspect_err(|_| {
			// SAFETY: no connection exists, so the library keeps no context.
			unsafe { ffi::reclaim(&asking) };
		})?;
		{
			let mut open = self.asking.lock();
			open.retain(|other| other.strong_count() > 0);
			open.push(Arc::downgrade(&asking));
		}
		Ok(Ssh { tailnet: Arc::clone(self), handle, asking })
	}
}

/// One login to a computer, closed on drop.
pub struct Ssh {
	/// The node, which stays open as long as the login does.
	tailnet: Arc<Tailnet>,
	/// The library's handle.
	handle:  u64,
	/// The user's side of the questions, lent to the library.
	asking:  Arc<Asking>,
}

impl Ssh {
	/// Logs in: blocks until the computer let this device in, or not.
	///
	/// # Errors
	/// [`Error::Unreachable`] when the computer does not answer,
	/// [`Error::Refused`] when nothing listens on the port,
	/// [`Error::Denied`] when the login was refused or given up,
	/// [`Error::HostKey`] when its host key is not one the tailnet vouches
	/// for, [`Error::Closed`] when closed meanwhile.
	pub fn login(&self) -> Result<(), Error> {
		let mut failure = Failure::new(self.tailnet.api);
		// SAFETY: the handle is ours; the error slot lives through the call.
		let code = unsafe { (self.tailnet.api.ssh_login)(self.handle, failure.slot()) };
		failure.status(code).map(drop).map_err(|error| match error {
			// A question released by `close` gave the login up, which the
			// library may report before it knows it was closed.
			Error::Denied(_) if self.asking.is_closed() => Error::Closed,
			error => error,
		})
	}

	/// Starts `command` without a terminal, with pipes for its streams:
	/// `input` gives it a standard input to write to, else it gets none.
	/// Several commands may run at once.
	///
	/// # Errors
	/// When the pipes or the thread that waits for the command cannot be
	/// made. A command that cannot start or the login's loss show in
	/// [`Running::wait`].
	pub fn run(&self, command: &str, input: bool) -> Result<Running, Error> {
		let command = ffi::c_string(command)?;
		let (stdin_far, stdin) = if input {
			let (far, near) = io::pipe()?;
			(Some(far), Some(near))
		} else {
			(None, None)
		};
		let (stdout, stdout_far) = io::pipe()?;
		let (stderr, stderr_far) = io::pipe()?;
		let (api, handle) = (self.tailnet.api, self.handle);
		// The far ends go into the thread, so that none leaks should it fail
		// to start. The pipes are close-on-exec, as std makes them: no child
		// of this process holds a far end open.
		let status = Builder::new("tailnet-ssh", Qos::User).spawn(move || {
			// The library owns the descriptors from here on, and closes them.
			let (stdin_far, stdout_far, stderr_far) =
				(stdin_far.map_or(-1, raw), raw(stdout_far), raw(stderr_far));
			let mut failure = Failure::new(api);
			// SAFETY: the handle is the login's, which the library answers
			// `closed` for once it is closed; the command is NUL-terminated
			// and valid through the call; the descriptors are open pipe ends
			// that nothing else owns now; the error slot lives through the
			// call.
			let status = unsafe {
				(api.ssh_run)(
					handle,
					command.as_ptr(),
					stdin_far,
					stdout_far,
					stderr_far,
					failure.slot(),
				)
			};
			failure.status(status)
		})?;
		Ok(Running { stdin, stdout, stderr, status })
	}

	/// Closes the login, from any thread: a waiting question ends without
	/// an answer first, then [`Ssh::login`] and every [`Running`] command
	/// end with [`Error::Closed`].
	pub fn close(&self) {
		self.asking.release();
		// SAFETY: the handle is ours; closing is allowed from any thread and
		// more than once, and the question that could keep it waiting is
		// released.
		unsafe { (self.tailnet.api.ssh_close)(self.handle) };
	}
}

impl std::fmt::Debug for Ssh {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Ssh")
			.field("handle", &self.handle)
			.finish_non_exhaustive()
	}
}

impl Drop for Ssh {
	fn drop(&mut self) {
		self.close();
		// SAFETY: `stn_ssh_close` returned, so no question is asked any more,
		// and the context was lent once, by `Tailnet::ssh`.
		unsafe { ffi::reclaim(&self.asking) };
	}
}

/// A command running on the computer.
///
/// Write its input and read its output on threads of their own, or all of
/// the output before [`Running::wait`]: a command that fills a pipe nobody
/// reads stops there.
#[derive(Debug)]
pub struct Running {
	/// Its standard input, when it was asked for; closing it ends the input.
	pub stdin:  Option<PipeWriter>,
	/// Its standard output.
	pub stdout: PipeReader,
	/// Its standard error.
	pub stderr: PipeReader,
	/// The thread that waits for it in the library.
	status:     JoinHandle<Result<i32, Error>>,
}

impl Running {
	/// Waits for the command to end: its exit status (255 also when a
	/// signal ended it). Its input ends first.
	///
	/// # Errors
	/// The command could not run, or the login closed meanwhile.
	pub fn wait(self) -> Result<i32, Error> {
		let Self { stdin, status, .. } = self;
		drop(stdin);
		status
			.join()
			.unwrap_or_else(|_| Err(Error::Failed(tr!("ssh.thread").into_owned())))
	}
}

/// The descriptor of a pipe end, which the caller no longer owns.
#[cfg(unix)]
fn raw(end: impl std::os::fd::IntoRawFd) -> c_int {
	end.into_raw_fd()
}

/// Targets without file descriptors have no library, so no login exists to
/// run a command: nothing reaches here.
#[cfg(not(unix))]
fn raw<T>(end: T) -> c_int {
	drop(end);
	-1
}
