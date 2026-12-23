//! Updating a remote host's Tern from this machine over its link: the
//! Update button in Settings › Hosts, Update remote host… in the palette
//! ([`HostUpdate`]) and `tern remote update HOST` ([`main`]).
//!
//! The host's service says what it is at every login
//! ([`Service`](super::Service)): its version, its build target, and how it
//! takes an update over the link. This machine asks the build service for
//! the newest build of the host's target (it answers anyone: no Stencil
//! account is involved) and, over a login that starts no session, sends a
//! user's own packaged service the build, its checksum and its short-lived
//! link (`update::over_link`), or has the system service, which installs as
//! root no build a client names, fetch the newest build itself
//! (`update::fetched`). The service downloads, checks and installs it,
//! reporting the download, and starts again as the new build.
//! Its windows reconnect at once, and its session daemons become the new
//! build in place, every program running on.

use std::{io, process::ExitCode};

use flume::Receiver;

use super::{
	HostSpec, SavedHost,
	client::{self, Options},
	hosts,
	proto::Build,
};
use crate::builds;

/// What a [`HostUpdate`] reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateEvent {
	/// The host is downloading `build` (`0.5.2 (abcdef0)`): bytes so far
	/// and its size.
	Downloading {
		/// The build.
		build:      String,
		/// Bytes downloaded.
		downloaded: u64,
		/// Its size.
		size:       u64,
	},
	/// The host installed the build and its service starts again as it.
	Installed(String),
	/// The host runs that build, the newest, already.
	Current(String),
	/// Why it failed.
	Failed(String),
}

/// An update of a host's service under way on a thread of its own,
/// reporting [`UpdateEvent`]s and waking whoever polls.
#[derive(Debug)]
pub struct HostUpdate {
	/// What the thread reports.
	events: Receiver<UpdateEvent>,
}

impl HostUpdate {
	/// Updates the service at `spec`, whose build target is `target`, to the
	/// newest build there. `wake` is called at every event.
	///
	/// # Errors
	/// The thread could not start.
	pub fn start(spec: HostSpec, target: String, wake: stencil_thread::Wake) -> io::Result<Self> {
		let (tx, events) = flume::unbounded();
		stencil_thread::Builder::new("tern-remote-update", stencil_thread::Qos::User).spawn(
			move || {
				let _span = tracing::debug_span!("remote_host_update", host = %spec.name()).entered();
				let mut emit = |event| {
					let _ = tx.send(event);
					wake.wake();
				};
				let ended = run(&spec, &target, &mut emit);
				emit(ended);
			},
		)?;
		Ok(Self { events })
	}

	/// The events reported since the last poll, in order.
	pub fn poll(&self) -> Vec<UpdateEvent> {
		let mut events = Vec::new();
		while let Ok(event) = self.events.try_recv() {
			events.push(event);
		}
		events
	}
}

/// Resolves the newest build of `target` and has the service at `spec`
/// install it, `emit`ting the download; how it ended.
fn run(spec: &HostSpec, target: &str, emit: &mut dyn FnMut(UpdateEvent)) -> UpdateEvent {
	let offer = match builds::newest(target) {
		Ok(offer) => offer,
		Err(why) => return UpdateEvent::Failed(why),
	};
	let label = offer.release.label();
	emit(UpdateEvent::Downloading {
		build:      label.clone(),
		downloaded: 0,
		size:       offer.size,
	});
	let build = Build::from(&offer);
	let mut progress = |downloaded, size| {
		emit(UpdateEvent::Downloading { build: label.clone(), downloaded, size });
	};
	let outcome = client::update_service(spec, &Options::default(), &build, &mut progress);
	match outcome {
		Ok(true) => {
			tracing::info!(build = %label, "remote host updated");
			UpdateEvent::Installed(label)
		},
		Ok(false) => UpdateEvent::Current(label),
		Err(why) => {
			tracing::warn!(error = %why, "remote host update failed");
			UpdateEvent::Failed(why)
		},
	}
}

/// The host `name` names: a saved host's name or address, else an address.
fn resolve(name: &str) -> Result<HostSpec, String> {
	hosts()
		.into_iter()
		.find(|SavedHost { spec, name: saved }| {
			saved.as_deref() == Some(name) || spec.to_string() == name
		})
		.map(|saved| saved.spec)
		.map_or_else(|| name.parse::<HostSpec>().map_err(|e| e.to_string()), Ok)
}

/// `tern remote update HOST`: brings remote host `HOST`'s service to the
/// newest build of its target over its link; for a service that takes no
/// update over the link, says what to run there.
pub(super) fn main(args: &[String]) -> ExitCode {
	let fail = |message: &str| {
		stencil_trace::errln!(
			"{}",
			stencil_i18n::tr!(
				"daemon.remote_upgrade.update",
				message = stencil_i18n::Arg::display(&message),
			)
		);
		ExitCode::FAILURE
	};
	let [host] = args else {
		stencil_trace::errln!("{}", stencil_i18n::tr!("daemon.remote_upgrade.usage_update_host"));
		return ExitCode::from(2);
	};
	let spec = match resolve(host) {
		Ok(spec) => spec,
		Err(why) => {
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.remote_upgrade.update_2",
					why = stencil_i18n::Arg::display(&why),
				)
			);
			return ExitCode::from(2);
		},
	};
	let options = Options::default();
	let service = match client::service_of(&spec, &options) {
		Ok(service) => service,
		Err(why) => return fail(&why),
	};
	if !(service.updates || service.fetches) {
		let run = if service.system {
			"sudo tern remote update"
		} else {
			"tern remote update"
		};
		return fail(&stencil_i18n::tr!(
			"daemon.remote_upgrade.runs_which_takes_no_update_link",
			host = stencil_i18n::Arg::display(&host),
			describe = stencil_i18n::Arg::display(&service.describe()),
			run = stencil_i18n::Arg::display(&run),
		));
	}
	let offer = match builds::newest(&service.target) {
		Ok(offer) => offer,
		Err(why) => return fail(&why),
	};
	let label = offer.release.label();
	if offer.release.commit == service.commit {
		stencil_trace::outln!(
			"{}",
			stencil_i18n::tr!(
				"daemon.remote_upgrade.runs_newest_build",
				host = stencil_i18n::Arg::display(&host),
				label = stencil_i18n::Arg::display(&label),
			)
		);
		return ExitCode::SUCCESS;
	}
	#[expect(clippy::cast_precision_loss, reason = "a size in MB for people")]
	let mb = offer.size as f64 / 1e6;
	stencil_trace::outln!(
		"{}",
		stencil_i18n::tr!(
			"daemon.remote_upgrade.downloads_mb",
			host = stencil_i18n::Arg::display(&host),
			label = stencil_i18n::Arg::display(&label),
			mb = format!("{:.1}", mb),
			describe = stencil_i18n::Arg::display(&service.describe()),
		)
	);
	match client::update_service(&spec, &options, &Build::from(&offer), &mut |_, _| {}) {
		Ok(true) => {
			stencil_trace::outln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.remote_upgrade.installed_service_starts_again_windows_reconnect",
					host = stencil_i18n::Arg::display(&host),
					label = stencil_i18n::Arg::display(&label),
				)
			);
			ExitCode::SUCCESS
		},
		Ok(false) => {
			stencil_trace::outln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.remote_upgrade.runs_newest_build",
					host = stencil_i18n::Arg::display(&host),
					label = stencil_i18n::Arg::display(&label),
				)
			);
			ExitCode::SUCCESS
		},
		Err(why) => fail(&why),
	}
}
