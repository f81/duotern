//! What a setup learns of the host: what [`INSPECT`](super::scripts::INSPECT)
//! (or its Windows twin) found ([`Report`]), how that has Tern's service
//! start ([`Start`]) and the key the service reports ([`HostKey`]).

use std::net::IpAddr;

use serde::Deserialize;

/// A Tern service already running on the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Running {
	/// None.
	#[default]
	None,
	/// The system's (systemd unit or launchd daemon).
	System,
	/// The user's own (systemd user unit, launch agent, Windows' user
	/// service).
	User,
	/// An older macOS agent that stops when the desktop session ends.
	Gui,
	/// A `tern remote serve` of the user's outside any service manager.
	Process,
}

/// A `tern` on the host that has what setting up takes (`--version`,
/// `tern remote host-key`, `tern remote install --user`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Tern {
	/// Where.
	pub(super) path:    String,
	/// What `tern --version` said (`0.5.1 (abc1234)`).
	pub(super) version: String,
}

/// What [`INSPECT`](super::scripts::INSPECT) (or its Windows twin) found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Report {
	/// `uname -s`; `Windows` on Windows.
	pub(super) os:      String,
	/// `uname -m`; on Windows the CPU as it names it, lowercase (`amd64`,
	/// `arm64`).
	pub(super) arch:    String,
	/// Whether the C library is musl (Linux).
	pub(super) musl:    bool,
	/// The user logged in as.
	pub(super) user:    String,
	/// A `tern` there that will do.
	pub(super) tern:    Option<Tern>,
	/// Where a `tern` too old (or broken) to use is, when no good one is:
	/// left alone, a current one goes into `~/.local` (on macOS into
	/// `~/Applications/Tern.app`, on Windows into
	/// `%LOCALAPPDATA%\Programs\Tern`, either replacing one there).
	pub(super) stale:   Option<String>,
	/// A Tern service running there.
	pub(super) service: Running,
	/// Whether the user's systemd manager answers.
	pub(super) systemd: bool,
	/// Whether systemd and logind run, so lingering would start the user's
	/// manager when it does not answer (no logind session over `ssh`).
	pub(super) logind:  bool,
	/// Whether the user's systemd manager lingers (runs without a login).
	pub(super) linger:  bool,
	/// `curl` or `wget`, whichever is there first (`Invoke-WebRequest` on
	/// Windows).
	pub(super) fetch:   Option<String>,
	/// `sha256sum` or `shasum`, whichever is there first (`Get-FileHash` on
	/// Windows).
	pub(super) hasher:  Option<String>,
	/// The host's own addresses, as its interfaces list them.
	pub(super) addrs:   Vec<IpAddr>,
}

impl Report {
	/// The report in a script's `@key=value` answers.
	pub(super) fn parse(pairs: &[(String, String)]) -> Self {
		let mut out = Self::default();
		let mut tern = None;
		let mut version = None;
		for (key, value) in pairs {
			let some = || Some(value.clone()).filter(|v| !v.is_empty());
			match key.as_str() {
				"os" => out.os.clone_from(value),
				"arch" => out.arch.clone_from(value),
				"libc" => out.musl = value == "musl",
				"user" => out.user.clone_from(value),
				"tern" => tern = some(),
				"stale" => out.stale = some(),
				"version" => version = value.strip_prefix("tern ").map(|v| v.trim().to_owned()),
				"service" => {
					out.service = match value.as_str() {
						"system" => Running::System,
						"user" => Running::User,
						"gui" => Running::Gui,
						"process" => Running::Process,
						_ => Running::None,
					};
				},
				"systemd" => out.systemd = value == "1",
				"logind" => out.logind = value == "1",
				"addr" => {
					// macOS names an IPv6 address's interface after a `%`.
					let addr = value.split('%').next().unwrap_or_default();
					out.addrs.extend(addr.parse::<IpAddr>());
				},
				"linger" => out.linger = value == "yes",
				"fetch" => out.fetch = some(),
				"hasher" => out.hasher = some(),
				_ => {},
			}
		}
		out.tern = tern
			.zip(version)
			.map(|(path, version)| Tern { path, version });
		out
	}

	/// The build service's target for the host ([`update::target`]'s names).
	///
	/// # Errors
	/// Tern has no build for the system or CPU.
	pub(super) fn target(&self) -> Result<&'static str, String> {
		let arm = matches!(self.arch.as_str(), "aarch64" | "arm64");
		let intel = matches!(self.arch.as_str(), "x86_64" | "amd64");
		Ok(match (self.os.as_str(), arm, intel, self.musl) {
			("Linux", true, _, false) => "linux-arm64",
			("Linux", true, _, true) => "linux-musl-arm64",
			("Linux", _, true, false) => "linux-x86_64",
			("Linux", _, true, true) => "linux-musl-x86_64",
			("Darwin", true, ..) => "macos-arm64",
			("Darwin", _, true, _) => "macos-x86_64",
			("Windows", true, ..) => "windows-arm64",
			("Windows", _, true, _) => "windows-x86_64",
			_ => {
				return Err(stencil_i18n::tr!(
					"daemon.remote_setup.has_no_build",
					os = stencil_i18n::Arg::display(&self.os),
					arch = stencil_i18n::Arg::display(&self.arch),
				));
			},
		})
	}

	/// The `tern` there, when it runs.
	pub(super) fn working(&self) -> Option<(&str, &str)> {
		let tern = self.tern.as_ref()?;
		Some((tern.path.as_str(), tern.version.as_str()))
	}

	/// Whether the host runs Windows (the Windows scripts answered).
	pub(super) fn windows(&self) -> bool {
		self.os == "Windows"
	}
}

/// How the service step starts Tern's service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Start {
	/// It runs already.
	Running,
	/// The system's runs: nothing to start.
	System,
	/// A systemd user unit.
	Systemd,
	/// A launch agent.
	Launchd,
	/// `tern remote serve --user`, detached.
	Detached,
	/// Windows' user service, which `tern remote install --user` starts
	/// and has start at every sign-in.
	Windows,
}

impl Start {
	/// How the host is set to serve: the service running there, else the
	/// host's own service manager.
	pub(super) fn plan(report: &Report) -> Self {
		match report.service {
			Running::System => Self::System,
			Running::User | Running::Process => Self::Running,
			Running::None if report.windows() => Self::Windows,
			Running::Gui => Self::Launchd,
			Running::None if report.os == "Darwin" => Self::Launchd,
			Running::None if report.systemd || report.logind => Self::Systemd,
			Running::None => Self::Detached,
		}
	}

	/// The script's `$start`.
	pub(super) const fn name(self) -> &'static str {
		match self {
			Self::Running => "running",
			Self::System => "system",
			Self::Systemd => "systemd",
			Self::Launchd => "launchd",
			Self::Detached => "detached",
			Self::Windows => "windows",
		}
	}

	/// The start the script's `@started` names.
	pub(super) fn named(name: &str) -> Option<Self> {
		[Self::Running, Self::System, Self::Systemd, Self::Launchd, Self::Detached, Self::Windows]
			.into_iter()
			.find(|start| start.name() == name)
	}
}

/// `tern remote host-key`'s answer.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(super) struct HostKey {
	/// The endpoint id.
	pub(super) endpoint_id: String,
	/// The `SHA256:` fingerprint.
	pub(super) fingerprint: String,
}

#[cfg(test)]
pub(super) mod tests {
	use super::*;

	/// The report the inspect script's `text` makes.
	pub(in crate::daemon::remote::setup) fn report(text: &str) -> Report {
		let pairs: Vec<(String, String)> = text
			.lines()
			.filter_map(|line| line.strip_prefix('@')?.split_once('='))
			.map(|(k, v)| (k.to_owned(), v.to_owned()))
			.collect();
		Report::parse(&pairs)
	}

	#[test]
	fn reports_map_to_build_targets() {
		let target = |text: &str| report(text).target();
		assert_eq!(target("@os=Linux\n@arch=aarch64\n@libc=gnu\n"), Ok("linux-arm64"));
		assert_eq!(target("@os=Linux\n@arch=aarch64\n@libc=musl\n"), Ok("linux-musl-arm64"));
		assert_eq!(target("@os=Linux\n@arch=x86_64\n@libc=gnu\n"), Ok("linux-x86_64"));
		assert_eq!(target("@os=Linux\n@arch=amd64\n@libc=musl\n"), Ok("linux-musl-x86_64"));
		assert_eq!(target("@os=Darwin\n@arch=arm64\n@libc=gnu\n"), Ok("macos-arm64"));
		assert_eq!(target("@os=Darwin\n@arch=x86_64\n@libc=gnu\n"), Ok("macos-x86_64"));
		assert_eq!(target("@os=Windows\n@arch=amd64\n"), Ok("windows-x86_64"));
		assert_eq!(target("@os=Windows\n@arch=arm64\n"), Ok("windows-arm64"));
		assert!(target("@os=Windows\n@arch=x86\n").is_err());
		assert!(target("@os=Linux\n@arch=riscv64\n").is_err());
		assert!(target("@os=FreeBSD\n@arch=amd64\n").is_err());
	}

	#[test]
	fn reports_tell_a_tern_that_runs_from_one_that_does_not() {
		let text = "noise=1\n@os=Linux\n@user=can\n@tern=/home/can/.local/bin/tern\n@version=tern \
		            0.5.1 (abc1234)\n@service=user\n@systemd=1\n@linger=yes\n@fetch=curl\n@\
		            hasher=sha256sum\n";
		let got = report(text);
		assert_eq!(got.working(), Some(("/home/can/.local/bin/tern", "0.5.1 (abc1234)")));
		assert_eq!(Start::plan(&got), Start::Running);
		assert!(got.linger);
		assert_eq!(got.fetch.as_deref(), Some("curl"));
		let old = report("@os=Linux\n@stale=/usr/local/bin/tern\n@service=none\n");
		assert_eq!((old.working(), old.stale.as_deref()), (None, Some("/usr/local/bin/tern")));
		assert_eq!(report("@tern=/usr/local/bin/tern\n@version=\n").working(), None);
		assert_eq!(Start::plan(&old), Start::Detached);
		assert_eq!(Start::plan(&report("@os=Linux\n@service=none\n@systemd=1\n")), Start::Systemd);
		assert_eq!(Start::plan(&report("@os=Linux\n@service=none\n@logind=1\n")), Start::Systemd);
		assert_eq!(Start::plan(&report("@os=Darwin\n@service=none\n")), Start::Launchd);
		assert_eq!(Start::plan(&report("@os=Darwin\n@service=gui\n")), Start::Launchd);
		assert_eq!(Start::plan(&report("@os=Darwin\n@service=user\n")), Start::Running);
		assert_eq!(Start::plan(&report("@os=Linux\n@service=system\n@systemd=1\n")), Start::System);
	}

	#[test]
	fn windows_reports_name_the_tern_service_and_addresses() {
		let got = report(
			&[
				"Windows PowerShell",
				"@os=Windows",
				"@arch=amd64",
				"@user=can",
				r"@tern=C:\Users\can\AppData\Local\Programs\Tern\tern.com",
				"@version=tern 0.6.0 (abc1234)",
				"@service=user",
				"@addr=192.168.1.20",
				"@addr=fe80::1%12",
				"@fetch=Invoke-WebRequest",
				"@hasher=Get-FileHash",
			]
			.join("\n"),
		);
		assert!(got.windows());
		assert_eq!(got.target(), Ok("windows-x86_64"));
		assert_eq!(
			got.working(),
			Some((r"C:\Users\can\AppData\Local\Programs\Tern\tern.com", "0.6.0 (abc1234)"))
		);
		assert_eq!(got.user, "can");
		assert_eq!(got.addrs, [
			"192.168.1.20".parse::<IpAddr>().unwrap(),
			"fe80::1".parse().unwrap()
		]);
		assert_eq!(Start::plan(&got), Start::Running);
		let fresh = report("@os=Windows\n@arch=arm64\n@stale=C:\\tern\\tern.exe\n@service=none\n");
		assert_eq!((fresh.working(), fresh.stale.as_deref()), (None, Some(r"C:\tern\tern.exe")));
		assert_eq!(Start::plan(&fresh), Start::Windows);
		assert_eq!(Start::named(Start::Windows.name()), Some(Start::Windows));
	}
}
