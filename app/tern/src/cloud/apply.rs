//! `tern cloud apply`: rebuilds a sent tab's checkouts and conversations on
//! the machine.
//!
//! Runs in a hidden pane of the machine's daemon on the job directory the
//! window uploaded (`<JOB_DIR>/<machine id>`: the manifest, a bundle per
//! checkout, an omp archive per conversation, perhaps the model sign-ins
//! and a GitHub token). It signs `gh` in and makes it git's credential
//! helper, sets the git identity where none is set, sends GitHub's SSH
//! URLs over HTTPS (the machine has no GitHub key), and for each checkout
//! clones the remote (or starts an empty repository for a full bundle),
//! or fetches into the environment's prepared repository, then rebuilds HEAD,
//! the index and the working tree at its `dir`. Environment checkouts run
//! maintenance (prepared) or setup (fresh), merge project notes into omp's
//! guidance and start services detached. Script/submodule warnings travel
//! back in `Landed`. Then the conversations: each omp version that packed one
//! is installed exactly (Tern's omp manager,
//! [`crate::managed::Root::install_pinned`]), the sign-ins are imported (`omp
//! auth import`, the file deleted whatever happens) and each archive is
//! unpacked in its pane's directory (`omp session unpack --cwd`). A discovery
//! installs the omp version it names, imports the sign-ins, writes its prompt
//! to [`discover::PROMPT_FILE`] and has the first pane typed
//! [`discover::TYPED`]. [`SENT`] ([`Landed`]) tells the window where each pane
//! starts and which session file each omp pane resumes (or what it is typed).
//! Every step prints `tern cloud: …`, which the window shows as
//! progress; git, gh and omp print through the same pane. A thin bundle that
//! can't be applied here (the clone failed, or its prerequisites are missing)
//! ends with [`NEEDS_HISTORY`] and no checkout left behind, and the window
//! sends the whole history instead.

use std::{
	collections::BTreeMap,
	fs::{self, File},
	io,
	path::{Path, PathBuf},
	process::{Command, ExitCode, Stdio},
};

use super::{
	MANIFEST, NEEDS_HISTORY, REF, SENT, SIGN_INS, TOKEN, discover,
	environment::{EnvironmentFile, ProjectKey},
	manifest::{Checkout, GitUser, Landed, LandedCheckout, LandedPane, Manifest},
};

/// Why apply stopped before the checkout was ready.
#[derive(Debug, thiserror::Error)]
enum Stop {
	/// The thin bundle can't be applied here: the window sends the whole
	/// history (exit [`NEEDS_HISTORY`]).
	#[error("{}", stencil_i18n::tr!("daemon.cloud_apply.checkout_needs_full_history"))]
	NeedsHistory,
	/// Anything else, said why (exit 1).
	#[error("{0}")]
	Failed(String),
}

impl From<String> for Stop {
	fn from(why: String) -> Self {
		Self::Failed(why)
	}
}

/// Applies the job directory `job` (relative to the current directory, the
/// daemon user's home) and returns the command's exit status.
pub fn run(job: &Path) -> ExitCode {
	let job = match std::path::absolute(job) {
		Ok(job) => job,
		Err(error) => {
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.cloud_apply.resolve",
					job = stencil_i18n::Arg::display(&job.display()),
					error = stencil_i18n::Arg::display(&error),
				)
			);
			return ExitCode::FAILURE;
		},
	};
	// The sign-ins go whatever happens.
	let _scrub = Scrub(job.join(SIGN_INS));
	match apply(&job) {
		Ok(dests) => {
			for dest in dests {
				stencil_trace::outln!("tern cloud: ready in {}", dest.display());
			}
			ExitCode::SUCCESS
		},
		Err(Stop::NeedsHistory) => ExitCode::from(NEEDS_HISTORY),
		Err(Stop::Failed(why)) => {
			stencil_trace::errln!("tern cloud: {why}");
			ExitCode::FAILURE
		},
	}
}

/// Removes a file when dropped (a secret that must not stay behind).
struct Scrub(PathBuf);

impl Drop for Scrub {
	fn drop(&mut self) {
		if let Err(error) = fs::remove_file(&self.0)
			&& error.kind() != io::ErrorKind::NotFound
		{
			warn(&stencil_i18n::tr!(
				"daemon.cloud_apply.remove",
				value_1 = stencil_i18n::Arg::display(&self.0.display()),
				error = stencil_i18n::Arg::display(&error),
			));
		}
	}
}

/// The steps, ending with the checkouts' expanded destinations.
fn apply(job: &Path) -> Result<Vec<PathBuf>, Stop> {
	step("reading the manifest");
	let path = job.join(MANIFEST);
	let manifest: Manifest = fs::read(&path)
		.map_err(|e| e.to_string())
		.and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()))
		.map_err(|why| {
			stencil_i18n::tr!(
				"daemon.cloud_apply.read",
				path = stencil_i18n::Arg::display(&path.display()),
				why = stencil_i18n::Arg::display(&why),
			)
		})?;
	let home = crate::session::home_dir();
	let dests = destinations(&home, &manifest.checkouts)?;
	if manifest.github {
		github(job);
	}
	configure(manifest.checkouts.iter().find_map(|c| c.user.as_ref()))?;
	let mut warnings = Vec::new();
	let mut made: Vec<&Path> = Vec::new();
	for (checkout, dest) in manifest.checkouts.iter().zip(&dests) {
		match rebuild(job, checkout, dest, &mut warnings) {
			Ok(()) => {
				if !checkout
					.environment
					.as_ref()
					.is_some_and(|env| env.prepared)
				{
					made.push(dest);
				}
			},
			Err(Stop::NeedsHistory) => {
				// The window sends every checkout again. Fresh clones are removed;
				// prepared repositories keep the snapshot's bundle prerequisites.
				for dest in made {
					let _ = fs::remove_dir_all(dest);
				}
				return Err(Stop::NeedsHistory);
			},
			Err(stop) => return Err(stop),
		}
	}
	apply_environments(
		job,
		&home,
		&manifest,
		&dests,
		&mut warnings,
		Path::new("bash"),
		&mut crate::daemon::remote::boot::launch_start,
	)?;
	let mut landed = arrive(job, &home, &manifest, &dests, &Omp::Managed)?;
	landed.warnings = warnings;
	write_landed(&home.join(SENT), &landed)?;
	// Preserve setup/maintenance logs, but not uploaded bundles or sign-ins.
	for file in manifest
		.checkouts
		.iter()
		.map(|checkout| checkout.bundle.as_str())
		.chain(
			manifest
				.conversations
				.iter()
				.map(|conversation| conversation.archive.as_str()),
		)
		.chain([MANIFEST, SIGN_INS, TOKEN])
	{
		if let Err(error) = fs::remove_file(job.join(file))
			&& error.kind() != io::ErrorKind::NotFound
		{
			warn(&stencil_i18n::tr!(
				"daemon.cloud_apply.remove_2",
				file = stencil_i18n::Arg::display(&file),
				error = stencil_i18n::Arg::display(&error),
			));
		}
	}
	let _ = fs::remove_dir(job);
	Ok(dests)
}

/// Every checkout's expanded destination ([`destination`]), refusing two
/// that share a folder or nest.
fn destinations(home: &Path, checkouts: &[Checkout]) -> Result<Vec<PathBuf>, String> {
	if checkouts.is_empty() {
		return Err(stencil_i18n::tr!("daemon.cloud_apply.manifest_names_no_checkout").into_owned());
	}
	let mut dests: Vec<PathBuf> = Vec::with_capacity(checkouts.len());
	for checkout in checkouts {
		let dest = match &checkout.environment {
			Some(environment) => environment_destination(home, &checkout.dir, environment.prepared)?,
			None => destination(home, &checkout.dir)?,
		};
		if let Some(other) = dests
			.iter()
			.find(|other| dest.starts_with(other) || other.starts_with(&dest))
		{
			return Err(stencil_i18n::tr!(
				"daemon.cloud_apply.two_checkouts_would_share",
				other = stencil_i18n::Arg::display(&other.display()),
				dest = stencil_i18n::Arg::display(&dest.display()),
			));
		}
		dests.push(dest);
	}
	Ok(dests)
}

/// Rebuilds `checkout` at `dest` from its bundle in `job`.
fn rebuild(
	job: &Path,
	checkout: &Checkout,
	dest: &Path,
	warnings: &mut Vec<String>,
) -> Result<(), Stop> {
	let bundle = job.join(&checkout.bundle);
	let prepared = checkout
		.environment
		.as_ref()
		.is_some_and(|env| env.prepared);
	if prepared {
		let mut verify = git(Some(dest), &["bundle", "verify"]);
		verify.arg(&bundle);
		if let Err(why) = execute(verify) {
			return Err(if checkout.full {
				Stop::Failed(why)
			} else {
				Stop::NeedsHistory
			});
		}
		// Snapshot remotes/upstream are build metadata, not the sent checkout's.
		let remotes = git(Some(dest), &["remote"])
			.output()
			.map_err(|e| e.to_string())?;
		if !remotes.status.success() {
			return Err(
				stencil_i18n::tr!("daemon.cloud_apply.read_prepared_checkout_s_remotes",)
					.into_owned()
					.into(),
			);
		}
		for remote in String::from_utf8_lossy(&remotes.stdout).lines() {
			execute(git(Some(dest), &["remote", "remove", remote]))?;
		}
		if let Some(remote) = &checkout.remote {
			execute(git(Some(dest), &["remote", "add", &remote.name, &remote.url]))?;
		}
	} else {
		match (checkout.full, &checkout.remote) {
			(false, Some(remote)) => {
				step(&stencil_i18n::tr!(
					"daemon.cloud_apply.cloning",
					url = stencil_i18n::Arg::display(&remote.url),
				));
				let mut clone = git(None, &[
					"clone",
					"--progress",
					"--no-checkout",
					"--origin",
					&remote.name,
					&remote.url,
				]);
				clone.env("GIT_TERMINAL_PROMPT", "0").arg(dest);
				let mut verify = git(Some(dest), &["bundle", "verify"]);
				verify.arg(&bundle);
				if execute(clone).and_then(|()| execute(verify)).is_err() {
					let _ = fs::remove_dir_all(dest);
					return Err(Stop::NeedsHistory);
				}
			},
			(_, remote) => {
				step("starting a repository");
				let mut init = git(None, &["init", "--quiet"]);
				init.arg(dest);
				execute(init)?;
				if let Some(remote) = remote {
					execute(git(Some(dest), &["remote", "add", &remote.name, &remote.url]))?;
				}
			},
		}
	}
	step(&stencil_i18n::tr!(
		"daemon.cloud_apply.unpacking",
		name = stencil_i18n::Arg::display(&checkout.name),
	));
	let mut fetch = git(Some(dest), &["fetch", "--quiet"]);
	fetch.arg(&bundle).arg(format!("{REF}:{REF}"));
	execute(fetch)?;
	step(&stencil_i18n::tr!(
		"daemon.cloud_apply.rebuilding",
		name = stencil_i18n::Arg::display(&checkout.name),
	));
	let in_dest = |args: &[&str]| execute(git(Some(dest), args));
	match (&checkout.branch, &checkout.head) {
		(Some(branch), Some(head)) => {
			in_dest(&["update-ref", &format!("refs/heads/{branch}"), head])?;
			in_dest(&["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")])?;
		},
		(Some(branch), None) => {
			in_dest(&["update-ref", "-d", &format!("refs/heads/{branch}")])?;
			in_dest(&["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")])?;
		},
		(None, Some(head)) => {
			in_dest(&["update-ref", "--no-deref", "HEAD", head])?;
		},
		(None, None) => {},
	}
	if prepared && let Some(branch) = &checkout.branch {
		for key in ["remote", "merge"] {
			let status =
				git(Some(dest), &["config", "--unset-all", &format!("branch.{branch}.{key}")])
					.status()
					.map_err(|e| e.to_string())?;
			if !status.success() && status.code() != Some(5) {
				return Err(
					stencil_i18n::tr!(
						"daemon.cloud_apply.clear_branch",
						branch = stencil_i18n::Arg::display(&branch),
						key = stencil_i18n::Arg::display(&key),
					)
					.into(),
				);
			}
		}
	}
	if let (Some(branch), Some(remote), Some(merge)) =
		(&checkout.branch, &checkout.remote, &checkout.merge)
	{
		in_dest(&["config", &format!("branch.{branch}.remote"), &remote.name])?;
		in_dest(&["config", &format!("branch.{branch}.merge"), merge])?;
	}
	in_dest(&["read-tree", "--reset", "-u", &checkout.worktree])?;
	in_dest(&["read-tree", &checkout.index])?;
	in_dest(&["update-ref", "-d", REF])?;
	if dest.join(".gitmodules").exists() {
		step("updating submodules");
		// The pane answers no prompt: a private submodule without
		// credentials fails rather than waits.
		let mut submodules = git(Some(dest), &["submodule", "update", "--init", "--recursive"]);
		submodules.env("GIT_TERMINAL_PROMPT", "0");
		if let Err(why) = execute(submodules) {
			warning(warnings, format!("submodules not updated: {why}"));
		}
	}
	Ok(())
}

/// Runs each project's scripts and merges its notes, then activates the primary
/// environment. Startup is injected so tests never launch detached services.
fn apply_environments(
	job: &Path,
	home: &Path,
	manifest: &Manifest,
	dests: &[PathBuf],
	warnings: &mut Vec<String>,
	bash: &Path,
	start: &mut impl FnMut(&Path, &str, &BTreeMap<String, String>, &Path) -> io::Result<()>,
) -> Result<(), Stop> {
	for (checkout, dest) in manifest.checkouts.iter().zip(dests) {
		let Some(environment) = &checkout.environment else {
			continue;
		};
		environment
			.definition
			.validate()
			.map_err(|e| e.to_string())?;
		let (name, script) = if environment.prepared {
			("maintenance", &environment.definition.maintenance)
		} else {
			("setup", &environment.definition.setup)
		};
		if !script.trim().is_empty() {
			step(&stencil_i18n::tr!(
				"daemon.cloud_apply.message",
				name = stencil_i18n::Arg::display(&name),
				name_2 = stencil_i18n::Arg::display(&checkout.name),
			));
			let result = (|| {
				let logs = home
					.join(super::JOB_DIR)
					.join(job.file_name().ok_or_else(|| {
						stencil_i18n::tr!("daemon.cloud_apply.job_has_no_name",).into_owned()
					})?);
				fs::create_dir_all(&logs).map_err(|e| e.to_string())?;
				let output = fs::OpenOptions::new()
					.create(true)
					.append(true)
					.open(logs.join(format!("{name}.log")))
					.map_err(|e| e.to_string())?;
				let mut command = Command::new(bash);
				command
					.args(["-lc", script])
					.current_dir(dest)
					.envs(&environment.definition.env)
					.stdin(Stdio::null())
					.stdout(output.try_clone().map_err(|e| e.to_string())?)
					.stderr(output);
				execute(command)
			})();
			if let Err(why) = result {
				warning(warnings, format!("{} {name} failed: {why}", checkout.name));
			}
		}
		merge_notes(
			&home.join(".omp/agent/AGENTS.md"),
			&environment.project,
			&environment.definition.notes,
		)?;
	}
	let Some((checkout, dest)) = manifest
		.checkouts
		.get(manifest.primary)
		.zip(dests.get(manifest.primary))
	else {
		return Err(
			stencil_i18n::tr!("daemon.cloud_apply.manifest_primary_checkout_missing",)
				.into_owned()
				.into(),
		);
	};
	if let Some(environment) = &checkout.environment {
		let path = home.join(".config/tern/environment.json");
		let previous = fs::read(&path)
			.ok()
			.and_then(|bytes| serde_json::from_slice::<EnvironmentFile>(&bytes).ok())
			.filter(|file| environment.prepared && file.project == environment.project);
		let installed = EnvironmentFile {
			project:         environment.project.clone(),
			version:         environment.version,
			definition_hash: environment.definition.hash(),
			commit:          previous
				.map_or_else(|| checkout.head.clone().unwrap_or_default(), |file| file.commit),
			dir:             dest.to_string_lossy().into_owned(),
			maintenance:     environment.definition.maintenance.clone(),
			start:           environment.definition.start.clone(),
			env:             environment.definition.env.clone(),
			applied:         true,
		};
		fs::create_dir_all(path.parent().expect("environment parent")).map_err(|e| e.to_string())?;
		let temp = path.with_extension(format!("tmp-{}", std::process::id()));
		let json = serde_json::to_vec_pretty(&installed).map_err(|e| e.to_string())?;
		fs::write(&temp, json)
			.and_then(|()| fs::rename(&temp, &path))
			.map_err(|e| e.to_string())?;
	}
	for (checkout, dest) in manifest.checkouts.iter().zip(dests) {
		if let Some(environment) = &checkout.environment
			&& !environment.definition.start.trim().is_empty()
			&& let Err(error) = start(
				dest,
				&environment.definition.start,
				&environment.definition.env,
				Path::new("/tmp/tern-boot/start.log"),
			) {
			warning(warnings, format!("{} start failed: {error}", checkout.name));
		}
	}
	Ok(())
}

/// One managed block per portable project; unrelated/user-written notes stay.
pub(crate) fn merge_notes(path: &Path, project: &ProjectKey, notes: &str) -> Result<(), String> {
	use std::fmt::Write as _;
	let text = match fs::read_to_string(path) {
		Ok(text) => text,
		Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
		Err(error) => return Err(error.to_string()),
	};
	// Hex identity prevents a remote/project string from forging a marker.
	let key = stencil_encoding::hex::encode(project.0.as_bytes());
	let begin = format!("<!-- tern-environment:{key} -->");
	let end = format!("<!-- /tern-environment:{key} -->");
	let mut merged = String::with_capacity(text.len() + notes.len() + begin.len() + end.len() + 64);
	let mut rest = text.as_str();
	while let Some(at) = rest.find(&begin) {
		merged.push_str(&rest[..at]);
		let tail = &rest[at + begin.len()..];
		let Some(close) = tail.find(&end) else {
			rest = &rest[at..];
			break;
		};
		rest = &tail[close + end.len()..];
		rest = rest.strip_prefix('\n').unwrap_or(rest);
	}
	merged.push_str(rest);
	if !notes.trim().is_empty() {
		if !merged.is_empty() && !merged.ends_with('\n') {
			merged.push('\n');
		}
		write!(merged, "{begin}\n## Cloud environment: {project}\n\n{}\n{end}\n", notes.trim_end())
			.expect("writing to a String cannot fail");
	}
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent).map_err(|e| e.to_string())?;
	}
	fs::write(path, merged).map_err(|e| e.to_string())
}

fn warning(warnings: &mut Vec<String>, message: String) {
	warn(&message);
	warnings.push(message);
}

/// Snapshot definitions may deliberately locate their repo outside home.
/// Existing repos are accepted only when the manifest marks them prepared.
fn environment_destination(home: &Path, dir: &str, prepared: bool) -> Result<PathBuf, String> {
	let path = if let Some(relative) = dir.strip_prefix("~/") {
		home.join(relative)
	} else if dir.starts_with('/') {
		PathBuf::from(dir)
	} else {
		return Err(stencil_i18n::tr!(
			"daemon.cloud_apply.invalid_environment_destination",
			dir = format!("{:?}", dir),
		));
	};
	let components = dir
		.strip_prefix("~/")
		.unwrap_or_else(|| dir.trim_start_matches('/'));
	if components.is_empty()
		|| components
			.split('/')
			.any(|part| part.is_empty() || part == "." || part == ".." || part.contains('\0'))
	{
		return Err(stencil_i18n::tr!(
			"daemon.cloud_apply.invalid_environment_destination",
			dir = format!("{:?}", dir),
		));
	}
	if prepared {
		if fs::symlink_metadata(&path).is_err() || path.is_symlink() || !path.join(".git").exists() {
			return Err(stencil_i18n::tr!(
				"daemon.cloud_apply.prepared_repository",
				path = stencil_i18n::Arg::display(&path.display()),
			));
		}
	} else if dir.starts_with("~/") {
		return destination(home, dir);
	} else if fs::symlink_metadata(&path).is_ok() {
		return Err(stencil_i18n::tr!(
			"daemon.cloud_apply.exists_already",
			path = stencil_i18n::Arg::display(&path.display()),
		));
	} else {
		fs::create_dir_all(path.parent().ok_or_else(|| {
			stencil_i18n::tr!("daemon.cloud_apply.destination_has_no_parent",).into_owned()
		})?)
		.map_err(|e| e.to_string())?;
	}
	Ok(path)
}

/// Which omp unpacks and imports: the exact version through Tern's omp
/// manager, or (tests) one executable for every version.
enum Omp {
	/// [`crate::managed::Root::install_pinned`] in this user's omp folder.
	Managed,
	/// This executable, whatever the version.
	#[cfg(test)]
	Fixed(PathBuf),
}

impl Omp {
	/// The executable of omp `version`, installed if need be.
	fn install(&self, version: &str) -> Result<PathBuf, String> {
		match self {
			Self::Managed => crate::managed::Root::locate(&crate::managed::OMP)
				.ok_or_else(|| {
					stencil_i18n::tr!("daemon.cloud_apply.no_folder_install_omp",).into_owned()
				})?
				.install_pinned(version)
				.map_err(|why| {
					stencil_i18n::tr!(
						"daemon.cloud_apply.install_omp",
						version = stencil_i18n::Arg::display(&version),
						why = stencil_i18n::Arg::display(&why),
					)
				}),
			#[cfg(test)]
			Self::Fixed(file) => Ok(file.clone()),
		}
	}
}

/// The panes' directories, then the conversations: each omp version
/// installed, the sign-ins imported and each archive unpacked in its pane's
/// directory; for a discovery, its prompt written and its pane typed omp on
/// it. What the window needs to open the tab.
fn arrive(
	job: &Path,
	home: &Path,
	manifest: &Manifest,
	dests: &[PathBuf],
	omp: &Omp,
) -> Result<Landed, String> {
	let checkouts = manifest
		.checkouts
		.iter()
		.zip(dests)
		.map(|(checkout, dest)| LandedCheckout {
			name: checkout.name.clone(),
			dir:  dest.to_string_lossy().into_owned(),
		})
		.collect();
	let mut panes = BTreeMap::new();
	for pane in &manifest.panes {
		let cwd = if Path::new(&pane.dir).is_absolute()
			&& manifest
				.checkouts
				.iter()
				.zip(dests)
				.any(|(checkout, dest)| {
					checkout.environment.is_some() && Path::new(&pane.dir).starts_with(dest)
				}) {
			let cwd = PathBuf::from(&pane.dir);
			fs::create_dir_all(&cwd).map_err(|e| e.to_string())?;
			cwd
		} else {
			pane_dir(home, &pane.dir)
		};
		panes.insert(pane.key.clone(), LandedPane {
			cwd:          cwd.to_string_lossy().into_owned(),
			session_file: None,
			typed:        None,
		});
	}
	let versions = manifest
		.conversations
		.iter()
		.map(|conversation| conversation.omp_version.as_str())
		.chain(
			manifest
				.discover
				.as_ref()
				.map(|discovery| discovery.omp_version.as_str()),
		);
	let mut installed: BTreeMap<&str, PathBuf> = BTreeMap::new();
	for version in versions {
		if !installed.contains_key(version) {
			step(&stencil_i18n::tr!(
				"daemon.cloud_apply.installing_omp",
				version = stencil_i18n::Arg::display(&version),
			));
			installed.insert(version, omp.install(version)?);
		}
	}
	if installed.is_empty() {
		return Ok(Landed { checkouts, panes, warnings: Vec::new() });
	}
	if manifest.sign_ins {
		step("importing model sign-ins");
		// The newest omp reads what every older one wrote.
		let newest = installed
			.iter()
			.max_by(|a, b| crate::signed::compare_versions(a.0, b.0))
			.map(|(_, file)| file)
			.expect("omp is installed");
		let file = job.join(SIGN_INS);
		let mut import = Command::new(newest);
		import.args(["auth", "import"]).arg(&file);
		let imported = execute(import);
		if let Err(error) = fs::remove_file(&file)
			&& error.kind() != io::ErrorKind::NotFound
		{
			warn(&stencil_i18n::tr!(
				"daemon.cloud_apply.remove_2",
				file = stencil_i18n::Arg::display(&file.display()),
				error = stencil_i18n::Arg::display(&error),
			));
		}
		imported.map_err(|why| {
			stencil_i18n::tr!(
				"daemon.cloud_apply.model_sign_ins_were_imported",
				why = stencil_i18n::Arg::display(&why),
			)
		})?;
	}
	let shell = std::env::var("SHELL").unwrap_or_default();
	for conversation in &manifest.conversations {
		let pane = panes.get_mut(&conversation.pane).ok_or_else(|| {
			stencil_i18n::tr!(
				"daemon.cloud_apply.conversation_names_no_pane_tab",
				archive = stencil_i18n::Arg::display(&conversation.archive),
			)
		})?;
		step("unpacking the omp conversation");
		let exe = &installed[conversation.omp_version.as_str()];
		let file = unpack(exe, &job.join(&conversation.archive), Path::new(&pane.cwd))?;
		let line = super::resume_line(Some(shell.as_str()), &file).ok_or_else(|| {
			stencil_i18n::tr!(
				"daemon.cloud_apply.quote_omp_resume_machine_s_shell",
				file = stencil_i18n::Arg::display(&file),
				shell = format!("{:?}", shell),
			)
		})?;
		pane.typed = Some(line);
		pane.session_file = Some(file);
	}
	if let Some(discovery) = &manifest.discover {
		step("writing the discovery prompt");
		let path = home.join(discover::PROMPT_FILE);
		let parent = path.parent().expect("the prompt's folder");
		fs::create_dir_all(parent)
			.and_then(|()| fs::write(&path, &discovery.prompt))
			.map_err(|e| {
				stencil_i18n::tr!(
					"daemon.cloud_apply.write",
					path = stencil_i18n::Arg::display(&path.display()),
					e = stencil_i18n::Arg::display(&e),
				)
			})?;
		let pane = manifest
			.panes
			.first()
			.and_then(|pane| panes.get_mut(&pane.key))
			.ok_or_else(|| {
				stencil_i18n::tr!("daemon.cloud_apply.discovery_has_no_pane",).into_owned()
			})?;
		pane.typed = Some(String::from(discover::TYPED));
	}
	Ok(Landed { checkouts, panes, warnings: Vec::new() })
}

/// `omp session unpack ARCHIVE --cwd DIR` with `exe`: the session file it
/// printed (its only output line), which must be on disk.
fn unpack(exe: &Path, archive: &Path, cwd: &Path) -> Result<String, String> {
	let mut command = Command::new(exe);
	command
		.args(["session", "unpack"])
		.arg(archive)
		.arg("--cwd")
		.arg(cwd)
		.stdin(Stdio::null())
		.stderr(Stdio::inherit());
	let output = command.output().map_err(|e| {
		stencil_i18n::tr!(
			"daemon.cloud_apply.run_omp_session_unpack",
			e = stencil_i18n::Arg::display(&e),
		)
	})?;
	if !output.status.success() {
		return Err(stencil_i18n::tr!(
			"daemon.cloud_apply.omp_session_unpack_failed",
			status = stencil_i18n::Arg::display(&output.status),
		));
	}
	let stdout = String::from_utf8_lossy(&output.stdout);
	let file = stdout
		.lines()
		.map(str::trim)
		.rfind(|line| !line.is_empty())
		.ok_or_else(|| {
			stencil_i18n::tr!("daemon.cloud_apply.omp_session_unpack_printed_no_session",).into_owned()
		})?;
	if !Path::new(file).is_absolute() || !Path::new(file).is_file() {
		return Err(stencil_i18n::tr!(
			"daemon.cloud_apply.omp_session_unpack_printed_which_no",
			file = format!("{:?}", file),
		));
	}
	Ok(file.to_owned())
}

/// A pane's home-relative directory (`~`, `~/work/pi/src`) expanded and
/// made if it is missing; home when it is malformed or can't be made.
fn pane_dir(home: &Path, dir: &str) -> PathBuf {
	let relative = match dir.strip_prefix("~/") {
		Some(relative) => relative,
		None if dir == "~" => return home.to_path_buf(),
		None => {
			warn(&stencil_i18n::tr!(
				"daemon.cloud_apply.pane_directory_under_home_starting_home",
				dir = format!("{:?}", dir),
			));
			return home.to_path_buf();
		},
	};
	if relative
		.split('/')
		.any(|part| part.is_empty() || part == "." || part == ".." || part.contains('\0'))
	{
		warn(&stencil_i18n::tr!(
			"daemon.cloud_apply.pane_directory_unsafe_starting_home",
			dir = format!("{:?}", dir),
		));
		return home.to_path_buf();
	}
	let path = home.join(relative);
	if !path.is_dir()
		&& let Err(error) = fs::create_dir_all(&path)
	{
		warn(&stencil_i18n::tr!(
			"daemon.cloud_apply.create_starting_home",
			path = stencil_i18n::Arg::display(&path.display()),
			error = stencil_i18n::Arg::display(&error),
		));
		return home.to_path_buf();
	}
	path
}

/// Writes `landed` to `path` whole (a rename: the window never reads half).
fn write_landed(path: &Path, landed: &Landed) -> Result<(), String> {
	let fail = |e: &dyn std::fmt::Display| format!("cannot write {}: {e}", path.display());
	let parent = path.parent().ok_or_else(|| fail(&"no parent folder"))?;
	fs::create_dir_all(parent).map_err(|e| fail(&e))?;
	let json = serde_json::to_vec_pretty(landed).map_err(|e| fail(&e))?;
	let tmp = parent.join(format!(".sent.json.{}", std::process::id()));
	fs::write(&tmp, json)
		.and_then(|()| fs::rename(&tmp, path))
		.map_err(|e| {
			let _ = fs::remove_file(&tmp);
			fail(&e)
		})
}

/// Expands a home-relative destination, creating safe parent directories.
/// Existing destinations and parents resolving outside home are rejected.
fn destination(home: &Path, dir: &str) -> Result<PathBuf, String> {
	let relative = dir
		.strip_prefix("~/")
		.filter(|path| !path.is_empty())
		.ok_or_else(|| {
			stencil_i18n::tr!(
				"daemon.cloud_apply.invalid_destination_expected_project",
				dir = format!("{:?}", dir),
			)
		})?;
	if relative
		.split('/')
		.any(|part| part.is_empty() || part == "." || part == ".." || part.contains('\0'))
	{
		return Err(stencil_i18n::tr!(
			"daemon.cloud_apply.invalid_destination_unsafe_path_component",
			dir = format!("{:?}", dir),
		));
	}
	let home = home.canonicalize().map_err(|e| {
		stencil_i18n::tr!(
			"daemon.cloud_apply.resolve_home",
			home = stencil_i18n::Arg::display(&home.display()),
			e = stencil_i18n::Arg::display(&e),
		)
	})?;
	let dest = home.join(relative);
	if fs::symlink_metadata(&dest).is_ok() {
		return Err(stencil_i18n::tr!(
			"daemon.cloud_apply.exists_already_move_aside_send_again",
			dest = stencil_i18n::Arg::display(&dest.display()),
		));
	}
	let mut parent = home.clone();
	let mut components = relative.split('/').peekable();
	while let Some(component) = components.next() {
		if components.peek().is_none() {
			break;
		}
		parent.push(component);
		match fs::create_dir(&parent) {
			Ok(()) => {},
			Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {},
			Err(e) => {
				return Err(stencil_i18n::tr!(
					"daemon.cloud_apply.create",
					parent = stencil_i18n::Arg::display(&parent.display()),
					e = stencil_i18n::Arg::display(&e),
				));
			},
		}
		let resolved = parent.canonicalize().map_err(|e| {
			stencil_i18n::tr!(
				"daemon.cloud_apply.resolve_2",
				parent = stencil_i18n::Arg::display(&parent.display()),
				e = stencil_i18n::Arg::display(&e),
			)
		})?;
		if !resolved.starts_with(&home) || !resolved.is_dir() {
			return Err(stencil_i18n::tr!(
				"daemon.cloud_apply.unsafe_destination_parent",
				parent = stencil_i18n::Arg::display(&parent.display()),
			));
		}
	}
	Ok(dest)
}

/// Signs `gh` in with the job's token and makes it git's credential helper
/// for `github.com`; the token file goes whatever happened. A failure is
/// a warning: the checkout still comes, private remotes just need a sign-in.
fn github(job: &Path) {
	step("signing in to GitHub");
	let token = job.join(TOKEN);
	let signed_in = File::open(&token)
		.map_err(|e| {
			stencil_i18n::tr!(
				"daemon.cloud_apply.read_2",
				token = stencil_i18n::Arg::display(&token.display()),
				e = stencil_i18n::Arg::display(&e),
			)
		})
		.and_then(|file| {
			let mut login = Command::new("gh");
			login
				.args(["auth", "login", "--hostname", "github.com", "--with-token"])
				.stdin(Stdio::from(file));
			execute(login)
		})
		.and_then(|()| {
			let mut setup = Command::new("gh");
			setup.args(["auth", "setup-git", "--hostname", "github.com"]);
			execute(setup)
		});
	if let Err(why) = signed_in {
		warn(&stencil_i18n::tr!(
			"daemon.cloud_apply.github_sign_failed",
			why = stencil_i18n::Arg::display(&why),
		));
	}
	if let Err(error) = fs::remove_file(&token)
		&& error.kind() != io::ErrorKind::NotFound
	{
		warn(&stencil_i18n::tr!(
			"daemon.cloud_apply.remove_3",
			token = stencil_i18n::Arg::display(&token.display()),
			error = stencil_i18n::Arg::display(&error),
		));
	}
}

/// Sets the git identity globally where none is set, and sends GitHub's
/// SSH URLs over HTTPS.
fn configure(user: Option<&GitUser>) -> Result<(), String> {
	step("configuring git");
	if let Some(user) = user {
		for (key, value) in [("user.name", &user.name), ("user.email", &user.email)] {
			let set = git(None, &["config", "--global", "--get", key])
				.stdout(Stdio::null())
				.status()
				.is_ok_and(|status| status.success());
			if !set {
				execute(git(None, &["config", "--global", key, value]))?;
			}
		}
	}
	for url in ["git@github.com:", "ssh://git@github.com/"] {
		execute(git(None, &[
			"config",
			"--global",
			"--fixed-value",
			"--replace-all",
			"url.https://github.com/.insteadOf",
			url,
			url,
		]))?;
	}
	Ok(())
}

/// `git [-C dir] <args>`, printing through the pane.
fn git(dir: Option<&Path>, args: &[&str]) -> Command {
	let mut command = Command::new("git");
	if let Some(dir) = dir {
		command.arg("-C").arg(dir);
	}
	command.args(args);
	command
}

/// Runs `command` to completion with the pane's standard streams; a
/// failure names the call (the program said why itself).
fn execute(mut command: Command) -> Result<(), String> {
	let what = describe(&command);
	match command.status() {
		Ok(status) if status.success() => Ok(()),
		Ok(status) => Err(stencil_i18n::tr!(
			"daemon.cloud_apply.failed",
			what = stencil_i18n::Arg::display(&what),
			status = stencil_i18n::Arg::display(&status),
		)),
		Err(error) => Err(stencil_i18n::tr!(
			"daemon.cloud_apply.run",
			what = stencil_i18n::Arg::display(&what),
			error = stencil_i18n::Arg::display(&error),
		)),
	}
}

/// `command` for people: its program and subcommand (`git clone`).
fn describe(command: &Command) -> String {
	let program = PathBuf::from(command.get_program());
	let program = program
		.file_name()
		.map_or_default(|p| p.to_string_lossy().into_owned());
	let mut args = command.get_args().map(|a| a.to_string_lossy());
	let mut subcommand = args.next();
	if subcommand.as_deref() == Some("-C") {
		args.next();
		subcommand = args.next();
	}
	match subcommand {
		Some(subcommand) => format!("{program} {subcommand}"),
		None => program,
	}
}

/// Prints a step for the pane (and the window's progress).
fn step(what: &str) {
	stencil_trace::outln!("tern cloud: {what}");
}

/// Prints a warning for the pane: something the checkout does without.
fn warn(what: &str) {
	stencil_trace::errln!("tern cloud: warning: {what}");
}

#[cfg(test)]
mod tests {
	use super::*;

	fn environment_plan(project: &str, prepared: bool) -> super::super::manifest::EnvPlan {
		use super::super::environment::{Definition, Size};
		super::super::manifest::EnvPlan {
			project: ProjectKey(project.into()),
			version: 7,
			prepared,
			definition: Definition {
				dir:         "~/project".into(),
				size:        Size::Small,
				setup:       "setup".into(),
				maintenance: "maintenance".into(),
				start:       "services".into(),
				env:         BTreeMap::new(),
				notes:       format!("Notes for {project}"),
			},
		}
	}

	fn git_output(dir: &Path, args: &[&str]) -> String {
		let output = git(Some(dir), args).output().unwrap();
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		String::from_utf8(output.stdout).unwrap().trim().to_owned()
	}

	#[test]
	fn prepared_repo_fetches_snapshot_thin_bundle_and_restores_branch_index_and_worktree() {
		let temp = tempfile::tempdir().unwrap();
		let source = temp.path().join("source");
		let dest = temp.path().join("prepared");
		let job = temp.path().join("job");
		fs::create_dir_all(&source).unwrap();
		fs::create_dir_all(&job).unwrap();
		git_output(&source, &["init", "-b", "main"]);
		fs::write(source.join("file"), "base\n").unwrap();
		git_output(&source, &["add", "file"]);
		git_output(&source, &[
			"-c",
			"user.name=Test",
			"-c",
			"user.email=test@example.com",
			"-c",
			"commit.gpgsign=false",
			"commit",
			"-m",
			"base",
		]);
		let base = git_output(&source, &["rev-parse", "HEAD"]);
		let mut clone = git(None, &["clone", "--no-hardlinks"]);
		clone.arg(&source).arg(&dest);
		execute(clone).unwrap();
		fs::write(dest.join("build-cache"), "keep snapshot artifacts").unwrap();
		git_output(&source, &["checkout", "-b", "topic"]);
		git_output(&source, &["remote", "add", "origin", "https://example.invalid/repo"]);
		git_output(&source, &["config", "branch.topic.remote", "origin"]);
		git_output(&source, &["config", "branch.topic.merge", "refs/heads/topic"]);
		fs::write(source.join("file"), "index\n").unwrap();
		git_output(&source, &["add", "file"]);
		fs::write(source.join("file"), "working tree\n").unwrap();
		fs::write(source.join("untracked"), "also sent\n").unwrap();
		let mut capture =
			super::super::capture::Capture::new(&source, &[], stencil_git::GitConfig::default())
				.unwrap();
		let bundle = capture.bundle_against(&base).unwrap();
		fs::copy(bundle, job.join(&capture.checkout.bundle)).unwrap();
		capture.checkout.dir = "~/prepared".into();
		capture.checkout.environment = Some(environment_plan("github.com/owner/repo", true));
		assert_eq!(environment_destination(temp.path(), "~/prepared", true).unwrap(), dest);
		let mut warnings = Vec::new();
		rebuild(&job, &capture.checkout, &dest, &mut warnings).unwrap();
		assert!(warnings.is_empty());
		assert_eq!(git_output(&dest, &["symbolic-ref", "--short", "HEAD"]), "topic");
		assert_eq!(git_output(&dest, &["rev-parse", "HEAD"]), base);
		assert_eq!(git_output(&dest, &["config", "branch.topic.remote"]), "origin");
		assert_eq!(git_output(&dest, &["config", "branch.topic.merge"]), "refs/heads/topic");
		assert_eq!(git_output(&dest, &["show", ":file"]), "index");
		assert_eq!(fs::read_to_string(dest.join("file")).unwrap(), "working tree\n");
		assert_eq!(fs::read_to_string(dest.join("untracked")).unwrap(), "also sent\n");
		assert_eq!(fs::read_to_string(dest.join("build-cache")).unwrap(), "keep snapshot artifacts");
		// A missing prerequisite asks for full history without deleting the image
		// repo.
		let missing = temp.path().join("missing");
		fs::create_dir(&missing).unwrap();
		git_output(&missing, &["init"]);
		assert!(matches!(
			rebuild(&job, &capture.checkout, &missing, &mut Vec::new()),
			Err(Stop::NeedsHistory)
		));
		assert!(missing.join(".git").is_dir());
	}

	#[test]
	fn environment_notes_replace_each_project_once_and_preserve_user_notes() {
		let temp = tempfile::tempdir().unwrap();
		let notes = temp.path().join("AGENTS.md");
		fs::write(&notes, "# Personal guidance\n").unwrap();
		let a = ProjectKey("github.com/team/a".into());
		let b = ProjectKey("github.com/team/b".into());
		merge_notes(&notes, &a, "old A").unwrap();
		merge_notes(&notes, &b, "B").unwrap();
		merge_notes(&notes, &a, "new A").unwrap();
		let once = fs::read_to_string(&notes).unwrap();
		merge_notes(&notes, &a, "new A").unwrap();
		assert_eq!(fs::read_to_string(&notes).unwrap(), once);
		assert!(!once.contains("old A"));
		assert!(once.starts_with("# Personal guidance\n"));
		assert_eq!(
			once
				.matches("## Cloud environment: github.com/team/a")
				.count(),
			1
		);
		assert_eq!(
			once
				.matches("## Cloud environment: github.com/team/b")
				.count(),
			1
		);
		merge_notes(&notes, &a, "").unwrap();
		let text = fs::read_to_string(&notes).unwrap();
		assert!(!text.contains("new A"));
		assert!(text.contains("## Cloud environment: github.com/team/b"));
	}

	#[cfg(unix)]
	#[test]
	fn environment_apply_selects_scripts_marks_applied_and_injects_detached_start() {
		use std::os::unix::fs::PermissionsExt as _;
		let temp = tempfile::tempdir().unwrap();
		let root = temp.path().canonicalize().unwrap();
		let home = root.as_path();
		let job = home.join(super::super::JOB_DIR).join("test-job");
		fs::create_dir_all(&job).unwrap();
		let bash = home.join("fake-bash");
		fs::write(
			&bash,
			"#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$1\" \"$2\" \"$PWD\" \"$PROJECT_FLAG\" >> \
			 \"$SCRIPT_CALLS\"\necho script-output\necho script-error >&2\n[ \"$2\" != 'fail' ]\n",
		)
		.unwrap();
		fs::set_permissions(&bash, fs::Permissions::from_mode(0o755)).unwrap();
		let calls = home.join("scripts");
		let mut a = environment_plan("github.com/team/a", true);
		let mut b = environment_plan("github.com/team/b", false);
		for env in [&mut a, &mut b] {
			env.definition
				.env
				.insert("SCRIPT_CALLS".into(), calls.to_string_lossy().into_owned());
			env.definition
				.env
				.insert("PROJECT_FLAG".into(), env.project.to_string());
		}
		b.definition.setup = "fail".into();
		let checkouts: Vec<Checkout> = [a, b]
			.into_iter()
			.enumerate()
			.map(|(n, env)| Checkout {
				name:        format!("repo-{n}"),
				dir:         format!("~/repo-{n}"),
				bundle:      format!("cloud-{n}.bundle"),
				branch:      Some("main".into()),
				head:        Some("new-head".into()),
				index:       "index".into(),
				worktree:    "worktree".into(),
				remote:      None,
				merge:       None,
				full:        false,
				user:        None,
				environment: Some(env),
			})
			.collect();
		let manifest = Manifest {
			checkouts,
			primary: 0,
			github: false,
			panes: Vec::new(),
			conversations: Vec::new(),
			sign_ins: false,
			discover: None,
		};
		let dests: Vec<PathBuf> = [home.join("repo-0"), home.join("repo-1")].into();
		for dest in &dests {
			fs::create_dir_all(dest.join(".git")).unwrap();
		}
		let old = EnvironmentFile {
			project:         ProjectKey("github.com/team/a".into()),
			version:         1,
			definition_hash: "old".into(),
			commit:          "build-commit".into(),
			dir:             dests[0].to_string_lossy().into_owned(),
			maintenance:     "old".into(),
			start:           "old".into(),
			env:             Default::default(),
			applied:         false,
		};
		let environment = home.join(".config/tern/environment.json");
		fs::create_dir_all(environment.parent().unwrap()).unwrap();
		fs::write(&environment, serde_json::to_vec(&old).unwrap()).unwrap();
		let mut started = Vec::new();
		let mut warnings = Vec::new();
		apply_environments(
			&job,
			home,
			&manifest,
			&dests,
			&mut warnings,
			&bash,
			&mut |dir, script, vars, log| {
				assert_eq!(log, Path::new("/tmp/tern-boot/start.log"));
				crate::daemon::remote::boot::launch_start_with(
					dir,
					script,
					vars,
					&home.join("start.log"),
					|command| {
						assert_eq!(command.get_program(), "bash");
						assert_eq!(command.get_args().collect::<Vec<_>>(), vec![
							std::ffi::OsStr::new("-lc"),
							std::ffi::OsStr::new("services")
						]);
						assert_eq!(command.get_current_dir(), Some(dir));
						assert!(command.get_envs().any(|(key, value)| key == "PROJECT_FLAG"
							&& value == vars.get("PROJECT_FLAG").map(std::ffi::OsStr::new)));
						started.push(dir.to_path_buf());
						Ok(())
					},
				)
			},
		)
		.unwrap();
		assert_eq!(started, dests);
		let scripts = fs::read_to_string(calls).unwrap();
		assert_eq!(scripts.lines().collect::<Vec<_>>(), [
			format!("-lc|maintenance|{}|github.com/team/a", dests[0].display()),
			format!("-lc|fail|{}|github.com/team/b", dests[1].display()),
		]);
		assert_eq!(warnings.len(), 1);
		assert!(warnings[0].contains("repo-1 setup failed"));
		for log in ["maintenance.log", "setup.log"] {
			let text = fs::read_to_string(job.join(log)).unwrap();
			assert!(text.contains("script-output") && text.contains("script-error"));
		}
		let installed: EnvironmentFile =
			serde_json::from_slice(&fs::read(&environment).unwrap()).unwrap();
		assert!(installed.applied);
		assert_eq!(installed.commit, "build-commit");
		assert_eq!(installed.version, 7);
		assert_eq!(
			installed.env,
			manifest.checkouts[0]
				.environment
				.as_ref()
				.unwrap()
				.definition
				.env
		);
		let notes = fs::read_to_string(home.join(".omp/agent/AGENTS.md")).unwrap();
		assert!(
			notes.contains("Notes for github.com/team/a")
				&& notes.contains("Notes for github.com/team/b")
		);
		// Base-template sends write the same file from the manifest after setup.
		let mut base = manifest;
		base.checkouts[0].environment.as_mut().unwrap().prepared = false;
		let mut base_warnings = Vec::new();
		apply_environments(
			&job,
			home,
			&base,
			&dests,
			&mut base_warnings,
			&bash,
			&mut |_, _, _, _| Err(io::Error::other("cannot spawn")),
		)
		.unwrap();
		assert!(
			base_warnings
				.iter()
				.any(|warning| warning.contains("repo-0 start failed: cannot spawn"))
		);
		let installed: EnvironmentFile =
			serde_json::from_slice(&fs::read(environment).unwrap()).unwrap();
		assert!(installed.applied);
		assert_eq!(installed.commit, "new-head");
		assert_eq!(fs::read_to_string(home.join(".omp/agent/AGENTS.md")).unwrap(), notes);
	}

	#[test]
	fn destinations_expand_home_and_create_nested_parents() {
		let home = tempfile::tempdir().unwrap();
		let expected = home.path().canonicalize().unwrap().join("work/pi");
		assert_eq!(destination(home.path(), "~/work/pi").unwrap(), expected);
		assert!(expected.parent().unwrap().is_dir());
		assert!(!expected.exists());
	}

	#[test]
	fn destinations_reject_non_home_paths_and_traversal() {
		let home = tempfile::tempdir().unwrap();
		for dir in [
			"",
			"~",
			"~/",
			"/tmp/pi",
			"work/pi",
			"~other/pi",
			"~/../pi",
			"~/work/../pi",
			"~/./pi",
			"~/work//pi",
			"~/pi/",
			"~/pi\0",
		] {
			assert!(destination(home.path(), dir).is_err(), "{dir:?}");
		}
		assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
	}

	#[test]
	fn destinations_report_an_unresolvable_home() {
		let root = tempfile::tempdir().unwrap();
		let missing = root.path().join("missing");
		assert!(
			destination(&missing, "~/pi")
				.unwrap_err()
				.contains("cannot resolve home")
		);
		assert!(!missing.exists());
	}

	#[test]
	fn destinations_reject_existing_checkouts_and_file_parents() {
		let home = tempfile::tempdir().unwrap();
		fs::create_dir(home.path().join("pi")).unwrap();
		assert!(
			destination(home.path(), "~/pi")
				.unwrap_err()
				.contains("exists already")
		);
		fs::write(home.path().join("work"), b"file").unwrap();
		assert!(destination(home.path(), "~/work/pi").is_err());
	}

	#[cfg(unix)]
	#[test]
	fn destinations_reject_escaping_and_dangling_symlinks() {
		let home = tempfile::tempdir().unwrap();
		let outside = tempfile::tempdir().unwrap();
		std::os::unix::fs::symlink(outside.path(), home.path().join("work")).unwrap();
		assert!(destination(home.path(), "~/work/nested/pi").is_err());
		assert!(!outside.path().join("nested").exists());
		std::os::unix::fs::symlink(outside.path().join("missing"), home.path().join("pi")).unwrap();
		assert!(destination(home.path(), "~/pi").is_err());
	}

	#[test]
	fn checkouts_may_not_share_or_nest_their_folders() {
		let home = tempfile::tempdir().unwrap();
		let checkout = |dir: &str| Checkout {
			name:        String::from("x"),
			dir:         String::from(dir),
			bundle:      String::from("cloud-0.bundle"),
			branch:      None,
			head:        None,
			index:       String::from("a"),
			worktree:    String::from("b"),
			remote:      None,
			merge:       None,
			full:        true,
			user:        None,
			environment: None,
		};
		let root = home.path().canonicalize().unwrap();
		assert_eq!(
			destinations(home.path(), &[checkout("~/work/pi"), checkout("~/web")]).unwrap(),
			[root.join("work/pi"), root.join("web")]
		);
		assert!(destinations(home.path(), &[checkout("~/work"), checkout("~/work/pi")]).is_err());
		assert!(destinations(home.path(), &[checkout("~/pi"), checkout("~/pi")]).is_err());
		assert!(destinations(home.path(), &[]).is_err());
	}

	#[test]
	fn pane_folders_are_made_under_home_or_fall_back_to_it() {
		let home = tempfile::tempdir().unwrap();
		assert_eq!(pane_dir(home.path(), "~"), home.path());
		assert_eq!(pane_dir(home.path(), "~/notes/today"), home.path().join("notes/today"));
		assert!(home.path().join("notes/today").is_dir());
		for dir in ["/etc", "~/../x", "~/a//b", "work"] {
			assert_eq!(pane_dir(home.path(), dir), home.path(), "{dir}");
		}
	}

	/// A stand-in omp in `dir` that logs its arguments to `dir/argv` and,
	/// asked to unpack `ARCHIVE`, makes `dir/sessions/ARCHIVE.jsonl` and
	/// prints its path (or fails, with `fail_unpack`).
	#[cfg(unix)]
	fn fake_omp(dir: &Path, fail_unpack: bool) -> PathBuf {
		use std::os::unix::fs::PermissionsExt as _;
		let script = dir.join("omp");
		let unpack = if fail_unpack {
			String::from("echo 'no room' >&2; exit 1")
		} else {
			format!(
				"mkdir -p '{0}/sessions'; f='{0}/sessions/'$(basename \"$3\" .tar).jsonl; : > \"$f\"; \
				 echo \"$f\"",
				dir.display()
			)
		};
		fs::write(
			&script,
			format!(
				"#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}/argv'\nif [ \"$1 $2\" = 'session unpack' ]; \
				 then {unpack}; fi\n",
				dir.display()
			),
		)
		.unwrap();
		fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
		script
	}

	#[cfg(unix)]
	fn conversations_manifest() -> Manifest {
		use super::super::manifest::{Conversation, Pane};
		Manifest {
			checkouts:     Vec::new(),
			primary:       0,
			github:        false,
			panes:         vec![
				Pane { key: String::from("0"), dir: String::from("~/pi/src") },
				Pane { key: String::from("1"), dir: String::from("~/web") },
				Pane { key: String::from("2"), dir: String::from("~") },
			],
			conversations: vec![
				Conversation {
					pane:        String::from("0"),
					archive:     String::from("conversation-0.tar"),
					omp_version: String::from("18.9.4"),
				},
				Conversation {
					pane:        String::from("1"),
					archive:     String::from("conversation-1.tar"),
					omp_version: String::from("18.10.0"),
				},
			],
			sign_ins:      true,
			discover:      None,
		}
	}

	#[cfg(unix)]
	#[test]
	fn conversations_unpack_in_their_panes_after_the_sign_ins() {
		let tmp = tempfile::tempdir().unwrap();
		let (home, job, bin) =
			(tmp.path().join("home"), tmp.path().join("job"), tmp.path().join("bin"));
		for dir in [&home, &job, &bin] {
			fs::create_dir_all(dir).unwrap();
		}
		for file in ["conversation-0.tar", "conversation-1.tar", SIGN_INS] {
			fs::write(job.join(file), b"x").unwrap();
		}
		let omp = fake_omp(&bin, false);
		let manifest = conversations_manifest();
		let landed = arrive(&job, &home, &manifest, &[], &Omp::Fixed(omp)).unwrap();
		let sessions = bin.join("sessions");
		let first = sessions
			.join("conversation-0.jsonl")
			.to_string_lossy()
			.into_owned();
		let second = sessions
			.join("conversation-1.jsonl")
			.to_string_lossy()
			.into_owned();
		let pane = |key: &str| landed.panes[key].clone();
		assert_eq!(pane("0").cwd, home.join("pi/src").to_string_lossy());
		assert_eq!(pane("0").session_file.as_deref(), Some(first.as_str()));
		assert!(
			pane("0")
				.typed
				.unwrap()
				.contains(&format!("--resume '{first}'"))
		);
		assert_eq!(pane("1").session_file.as_deref(), Some(second.as_str()));
		assert_eq!(pane("2").cwd, home.to_string_lossy());
		assert_eq!(pane("2").session_file, None);
		assert!(home.join("pi/src").is_dir() && home.join("web").is_dir());
		assert!(!job.join(SIGN_INS).exists(), "the sign-ins stayed behind");
		let argv = fs::read_to_string(bin.join("argv")).unwrap();
		assert_eq!(argv.lines().collect::<Vec<_>>(), [
			format!("auth import {}", job.join(SIGN_INS).display()),
			format!(
				"session unpack {} --cwd {}",
				job.join("conversation-0.tar").display(),
				home.join("pi/src").display()
			),
			format!(
				"session unpack {} --cwd {}",
				job.join("conversation-1.tar").display(),
				home.join("web").display()
			),
		]);
		// What the window reads, whole.
		let sent = home.join(SENT);
		write_landed(&sent, &landed).unwrap();
		let read: Landed = serde_json::from_slice(&fs::read(&sent).unwrap()).unwrap();
		assert_eq!(read, landed);
	}

	#[cfg(unix)]
	#[test]
	fn a_failed_unpack_fails_apply_and_the_sign_ins_still_go() {
		let tmp = tempfile::tempdir().unwrap();
		let (home, job, bin) =
			(tmp.path().join("home"), tmp.path().join("job"), tmp.path().join("bin"));
		for dir in [&home, &job, &bin] {
			fs::create_dir_all(dir).unwrap();
		}
		fs::write(job.join(SIGN_INS), b"{}").unwrap();
		let omp = fake_omp(&bin, true);
		let error =
			arrive(&job, &home, &conversations_manifest(), &[], &Omp::Fixed(omp)).unwrap_err();
		assert!(error.contains("omp session unpack failed"), "{error}");
		assert!(!job.join(SIGN_INS).exists());
	}

	#[cfg(unix)]
	#[test]
	fn a_discovery_imports_the_sign_ins_and_types_omp_on_its_prompt() {
		use super::super::manifest::{Discover, Pane};
		let tmp = tempfile::tempdir().unwrap();
		let (home, job, bin) =
			(tmp.path().join("home"), tmp.path().join("job"), tmp.path().join("bin"));
		for dir in [&home, &job, &bin] {
			fs::create_dir_all(dir).unwrap();
		}
		fs::write(job.join(SIGN_INS), b"{}").unwrap();
		let omp = fake_omp(&bin, false);
		let manifest = Manifest {
			checkouts:     Vec::new(),
			primary:       0,
			github:        false,
			panes:         vec![Pane { key: String::from("0"), dir: String::from("~/pi") }],
			conversations: Vec::new(),
			sign_ins:      true,
			discover:      Some(Discover {
				prompt:      String::from("You are setting up a cloud environment for pi"),
				omp_version: String::from("18.9.4"),
			}),
		};
		let landed = arrive(&job, &home, &manifest, &[], &Omp::Fixed(omp)).unwrap();
		let pane = &landed.panes["0"];
		assert_eq!(pane.cwd, home.join("pi").to_string_lossy());
		assert_eq!(pane.typed.as_deref(), Some(discover::TYPED));
		assert_eq!(pane.session_file, None);
		assert_eq!(
			fs::read_to_string(home.join(discover::PROMPT_FILE)).unwrap(),
			"You are setting up a cloud environment for pi"
		);
		let argv = fs::read_to_string(bin.join("argv")).unwrap();
		assert_eq!(argv.lines().collect::<Vec<_>>(), [format!(
			"auth import {}",
			job.join(SIGN_INS).display()
		)]);
		assert!(!job.join(SIGN_INS).exists(), "the sign-ins stayed behind");
	}

	#[test]
	fn a_tab_without_conversations_needs_no_omp() {
		let tmp = tempfile::tempdir().unwrap();
		let mut manifest = Manifest {
			checkouts:     Vec::new(),
			primary:       0,
			github:        false,
			panes:         vec![super::super::manifest::Pane {
				key: String::from("0"),
				dir: String::from("~/pi"),
			}],
			conversations: Vec::new(),
			sign_ins:      false,
			discover:      None,
		};
		let omp = Omp::Fixed(tmp.path().join("no-omp-here"));
		let landed = arrive(tmp.path(), tmp.path(), &manifest, &[], &omp).unwrap();
		assert_eq!(landed.panes["0"].cwd, tmp.path().join("pi").to_string_lossy());
		manifest.panes.clear();
		assert!(
			arrive(tmp.path(), tmp.path(), &manifest, &[], &omp)
				.unwrap()
				.panes
				.is_empty()
		);
	}

	#[test]
	fn calls_are_named_by_program_and_subcommand() {
		assert_eq!(
			describe(&git(Some(Path::new("/w/repo")), &["read-tree", "--reset"])),
			"git read-tree"
		);
		assert_eq!(describe(&git(None, &["config", "--global", "x"])), "git config");
		let mut gh = Command::new("/usr/local/bin/gh");
		gh.args(["auth", "login"]);
		assert_eq!(describe(&gh), "gh auth");
		assert_eq!(describe(&Command::new("git")), "git");
	}
}
