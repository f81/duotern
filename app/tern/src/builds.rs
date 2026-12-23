//! The build service's side of Tern's builds: what asks it for the newest
//! build of a target (or, for a cloud machine, the one of this version) and
//! takes its answer only as the build's signed manifest has it.
//!
//! `GET /api/products/tern/latest/{target}` answers anyone, signed in or not.
//! The answer isn't trusted with what the build is: the build's signed
//! manifest (`/web/tern/{version}/tern-build-manifest.txt` and its `.sig`,
//! [`crate::signed`]) must verify with Stencil's release key, be Tern's, of
//! the version answered (stable, for the newest build), and list the answer's
//! archive for the target, and its size and SHA-256 are the manifest's
//! ([`Offer::vouch`]); a build without one, or with any of that wrong, is
//! refused with the reason. Only an exact version (the one a cloud machine
//! matches, [`matching`]) older than [`crate::signed::TERN_FLOOR`] is taken
//! without one. The updater ([`crate::update`]) and what installs Tern on
//! another computer (`tern remote`, a setup over the tailnet, cloud machines)
//! ask here, so every build is checked the same way before it is named.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::signed;

/// Environment variable naming another build service origin (a local one
/// in development).
pub const BUILD_URL_ENV: &str = "TERN_BUILD_URL";

/// The build service when [`BUILD_URL_ENV`] is unset.
pub const DEFAULT_BUILD_URL: &str = "https://build.stencil.so";

/// The product Tern's builds are published under.
const PRODUCT: &str = "tern";

/// The budget of a request to the build service.
const API_TIMEOUT: Duration = Duration::from_secs(30);

/// The build service origin: [`BUILD_URL_ENV`] when set, else
/// [`DEFAULT_BUILD_URL`]; without a trailing slash.
pub fn build_url() -> String {
	std::env::var(BUILD_URL_ENV)
		.ok()
		.map(|v| v.trim().trim_end_matches('/').to_owned())
		.filter(|v| !v.is_empty())
		.unwrap_or_else(|| DEFAULT_BUILD_URL.to_owned())
}

/// A published build: what an update installs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
	/// The build id (`YYYYMMDD-HHMMSS-<sha7>`).
	pub id:         String,
	/// The workspace version it carries.
	pub version:    String,
	/// The commit it was built from.
	pub commit:     String,
	/// When CI made it (RFC 3339).
	pub created_at: String,
}

impl Release {
	/// How to name it: `0.1.0 (abc1234)`.
	pub fn label(&self) -> String {
		format!("{} ({})", self.version, crate::short_commit(&self.commit))
	}
}

/// The build service's answer for a target: the release, its archive and
/// a short-lived link to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
	/// The build.
	pub(crate) release:       Release,
	/// The archive's file name.
	pub(crate) name:          String,
	/// Its size in bytes.
	pub(crate) size:          u64,
	/// Its SHA-256, lowercase hex.
	pub(crate) sha256:        String,
	/// A short-lived link to it on the build service's own host.
	pub(crate) download:      String,
	/// A tree patch from the build installed, when the build service has
	/// one ready.
	pub(crate) patch:         Option<Patch>,
	/// No patch yet, but the build service is making one
	/// (`"patch_pending": true`): the update waits for it
	/// ([`crate::update::patch_wait`]).
	pub(crate) patch_pending: bool,
	/// The tree digest the build's signed manifest lists for the archive's
	/// target (tree patches, `update::tree`): a patch is used only when it makes
	/// this tree.
	pub(crate) tree:          Option<String>,
}

impl Offer {
	/// The bytes an update expects to download: the patch's, else the
	/// archive's.
	#[cfg(desktop)]
	pub(crate) fn download_size(&self) -> u64 {
		self.patch.as_ref().map_or(self.size, |p| p.size)
	}

	/// The offer as the build's signed manifest on `base` has it
	/// ([`signed::signed`]): Tern's, of the version answered (and the one
	/// asked for by name, `exact`; else stable), listing the archive answered
	/// (`Tern-<version>-<target>.zip` or `.tar.gz`) for `target`, whose size,
	/// SHA-256 and tree digest it takes. An `exact` version older than
	/// [`signed::TERN_FLOOR`] without a manifest is taken as answered (with
	/// no tree digest: never patched).
	///
	/// # Errors
	/// Why the build isn't installed, to show.
	pub(crate) fn vouch(
		self,
		base: &str,
		target: &str,
		exact: Option<&str>,
	) -> Result<Self, String> {
		let version = self.release.version.as_str();
		let refuse = |why: &signed::Refusal| {
			tracing::warn!(build = %self.release.id, reason = %why, "update not signed by Stencil");
			stencil_i18n::tr!(
				"core.update.this_build_isn_t_signed_by_stencil_why",
				why = stencil_i18n::Arg::display(why)
			)
		};
		if let Some(asked) = exact.filter(|asked| *asked != version) {
			let found = version.to_owned();
			return Err(refuse(&signed::Refusal::Version { expected: asked.to_owned(), found }));
		}
		let archive =
			[format!("Tern-{version}-{target}.zip"), format!("Tern-{version}-{target}.tar.gz")];
		if !archive.contains(&self.name) {
			let why =
				signed::Refusal::Missing { name: self.name.clone(), target: target.to_owned() };
			return Err(refuse(&why));
		}
		let wanted = signed::Wanted {
			product: PRODUCT,
			version,
			stable: exact.is_none(),
			target,
			name: &self.name,
		};
		let signed = match signed::signed(base, wanted) {
			Ok(signed) => signed,
			Err(signed::Refusal::Absent)
				if exact.is_some() && !signed::required(version, signed::TERN_FLOOR) =>
			{
				tracing::info!(build = %self.release.id, "unsigned build from before the signing floor taken");
				return Ok(Self { tree: None, ..self });
			},
			Err(why) => return Err(refuse(&why)),
		};
		Ok(Self { size: signed.file.size, sha256: signed.file.sha256, tree: signed.tree, ..self })
	}
}

/// A tree patch (`update::tree`) that makes an [`Offer`]'s package from the
/// files of the build installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Patch {
	/// The build id it starts from.
	pub(crate) from:   String,
	/// Its size in bytes.
	pub(crate) size:   u64,
	/// Its SHA-256, lowercase hex.
	pub(crate) sha256: String,
	/// A short-lived link to it on the build service's own host.
	pub(crate) url:    String,
}

/// `GET /api/products/tern/latest/{target}`'s body.
#[derive(Deserialize)]
struct Latest {
	build:         Release,
	file:          LatestFile,
	download:      String,
	/// Read apart ([`LatestPatch`]): a patch Tern can't use is no reason to
	/// refuse the build.
	#[serde(default)]
	patch:         Option<serde_json::Value>,
	/// The patch from the build named as installed is queued or being made.
	#[serde(default)]
	patch_pending: bool,
}

/// The patch in [`Latest`].
#[derive(Deserialize)]
struct LatestPatch {
	format: String,
	from:   String,
	size:   u64,
	sha256: String,
	url:    String,
}

/// Whether `s` is a SHA-256 in lowercase hex.
pub(crate) fn is_sha256(s: &str) -> bool {
	s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The tree patch in `patch`, when it is one Tern can use.
fn parse_patch(patch: serde_json::Value) -> Option<Patch> {
	let patch: LatestPatch = serde_json::from_value(patch)
		.inspect_err(|error| tracing::warn!(error = %error, "ignoring the update's patch"))
		.ok()?;
	let sha256 = patch.sha256.to_ascii_lowercase();
	(patch.format == "tree" && is_sha256(&sha256)).then_some(Patch {
		from: patch.from,
		size: patch.size,
		sha256,
		url: patch.url,
	})
}

/// The file in [`Latest`].
#[derive(Deserialize)]
struct LatestFile {
	name:   String,
	size:   u64,
	sha256: String,
}

/// Reads the build service's answer, refusing names that could leave the
/// updates folder.
fn parse_offer(body: &[u8]) -> Result<Offer, String> {
	let latest: Latest = serde_json::from_slice(body).map_err(|e| {
		stencil_i18n::tr!(
			"core.update.the_build_service_s_answer_is_not_a_build",
			e = stencil_i18n::Arg::display(&e)
		)
	})?;
	let plain = |s: &str| {
		!s.is_empty()
			&& !s.starts_with('.')
			&& s
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
	};
	if !plain(&latest.build.id) || !plain(&latest.file.name) {
		return Err(
			stencil_i18n::tr!("core.update.the_build_service_named_a_build_or_file_tern").into_owned(),
		);
	}
	let sha256 = latest.file.sha256.to_ascii_lowercase();
	if !is_sha256(&sha256) {
		return Err(
			stencil_i18n::tr!("core.update.the_build_service_sent_no_sha_256_for_the").into_owned(),
		);
	}
	Ok(Offer {
		release: latest.build,
		name: latest.file.name,
		size: latest.file.size,
		sha256,
		download: latest.download,
		patch_pending: latest.patch.is_none() && latest.patch_pending,
		patch: latest.patch.and_then(parse_patch),
		tree: None,
	})
}

/// Asks `base` for the newest build of `target`; `None` when it has none.
/// With `from_commit`, the commit of the build installed, the answer
/// carries a patch from it when the build service has one ready. As its
/// signed manifest has it ([`Offer::vouch`]): a build without one is an
/// error.
pub(crate) fn latest(
	base: &str,
	target: &str,
	from_commit: Option<&str>,
) -> Result<Option<Offer>, String> {
	ask(base, request(&latest_url(base, target, from_commit)))?
		.map(|offer| offer.vouch(base, target, None))
		.transpose()
}

/// Where [`latest`] asks `base` for the newest build of `target`, naming
/// `from_commit` when it is a commit.
pub(crate) fn latest_url(base: &str, target: &str, from_commit: Option<&str>) -> String {
	let mut url = format!("{base}/api/products/{PRODUCT}/latest/{target}");
	if let Some(commit) =
		from_commit.filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_alphanumeric()))
	{
		url.push_str("?from_commit=");
		url.push_str(commit);
	}
	url
}

/// Asks `base` for the newest published build of exactly `version` for
/// `target`; `None` when it has none (or `version` can't name one). As its
/// signed manifest has it ([`Offer::vouch`]).
#[cfg(desktop)]
pub(crate) fn exact(base: &str, target: &str, version: &str) -> Result<Option<Offer>, String> {
	let named = !version.is_empty()
		&& !version.starts_with('.')
		&& version
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'));
	if !named {
		return Ok(None);
	}
	// One path segment: a `+` would read as a space.
	let segment = version.replace('+', "%2B");
	ask(base, request(&format!("{base}/api/products/{PRODUCT}/versions/{segment}/{target}")))?
		.map(|offer| offer.vouch(base, target, Some(version)))
		.transpose()
}

/// A `GET url` of the build service, answered in JSON.
pub(crate) fn request(url: &str) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
	crate::http::agent(Some(API_TIMEOUT))
		.get(url)
		.header("Accept", stencil_filetype::mime::APPLICATION_JSON)
}

/// Sends `request` ([`request`]) to the build service at `base`: its
/// build, or `None` for `404`.
pub(crate) fn ask(
	base: &str,
	request: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
) -> Result<Option<Offer>, String> {
	let mut response = request.call().map_err(|e| {
		stencil_i18n::tr!(
			"core.update.could_not_reach_base_e",
			base = base,
			e = stencil_i18n::Arg::display(&e)
		)
	})?;
	let status = response.status().as_u16();
	let body = response.body_mut().read_to_vec().map_err(|e| {
		stencil_i18n::tr!(
			"core.update.could_not_read_the_answer_from_base_e",
			base = base,
			e = stencil_i18n::Arg::display(&e)
		)
	})?;
	match status {
		200 => parse_offer(&body).map(Some),
		404 => Ok(None),
		_ => Err(stencil_i18n::tr!(
			"core.update.the_build_service_answered_status",
			status = stencil_i18n::Arg::display(&status)
		)),
	}
}

/// The newest build of `target` on the build service ([`build_url`]),
/// asked for without a sign-in: what a kick off installs on a machine, or
/// an update installs on a remote host. As its signed manifest has it
/// ([`Offer::vouch`]): the machine checks what it downloads against that
/// SHA-256.
///
/// # Errors
/// The service unreachable or failing, no build of `target`, or one not
/// signed by Stencil.
pub(crate) fn newest(target: &str) -> Result<Offer, String> {
	latest(&build_url(), target, None)?.ok_or_else(|| {
		stencil_i18n::tr!(
			"core.update.the_build_service_has_no_target_build_of_tern",
			target = stencil_i18n::Arg::display(&target)
		)
	})
}

/// The build of `target` a cloud machine runs beside this window, asked
/// for without a sign-in: this Tern's own version ([`crate::VERSION`]) when
/// the build service ([`build_url`]) has it for `target`, so both read and
/// write the same job formats, else the newest.
///
/// # Errors
/// The service unreachable or failing, or no build of `target`.
#[cfg(desktop)]
pub(crate) fn matching(target: &str) -> Result<Offer, String> {
	matching_at(&build_url(), target, crate::VERSION)
}

/// [`matching`] at `base` for `version`.
#[cfg(desktop)]
pub(crate) fn matching_at(base: &str, target: &str, version: &str) -> Result<Offer, String> {
	if let Some(offer) = exact(base, target, version)? {
		return Ok(offer);
	}
	tracing::info!(version, target, "no build of this version for the machine; using the newest");
	latest(base, target, None)?.ok_or_else(|| {
		stencil_i18n::tr!(
			"core.update.the_build_service_has_no_target_build_of_tern",
			target = stencil_i18n::Arg::display(&target)
		)
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn offers_refuse_paths_and_missing_checksums() {
		let body = |id: &str, name: &str, sha: &str| {
			format!(
				r#"{{"build":{{"id":"{id}","product":"tern","version":"0.1.0","commit":"abcdef0123","created_at":"2026-09-30T12:00:00Z","files":[]}},"file":{{"name":"{name}","platform":"macos","arch":"arm64","size":3,"sha256":"{sha}"}},"download":"https://r2/x"}}"#
			)
		};
		let sha = "A".repeat(64);
		let offer = parse_offer(
			body("20260930-120000-abcdef0", "Tern-0.1.0-macos-arm64.zip", &sha).as_bytes(),
		)
		.expect("offer");
		assert_eq!(offer.sha256, "a".repeat(64));
		assert_eq!(offer.release.label(), "0.1.0 (abcdef0)");
		assert!(parse_offer(body("../x", "a.zip", &sha).as_bytes()).is_err());
		assert!(parse_offer(body("id", "../../a.zip", &sha).as_bytes()).is_err());
		assert!(parse_offer(body("id", ".hidden", &sha).as_bytes()).is_err());
		assert!(parse_offer(body("id", "a.zip", "abc").as_bytes()).is_err());
	}

	#[test]
	fn offers_keep_only_tree_patches_they_can_use() {
		let body = |patch: &str| {
			format!(
				r#"{{"build":{{"id":"b","version":"0.1.0","commit":"abcdef0123","created_at":"2026-09-30T12:00:00Z"}},"file":{{"name":"a.zip","size":3,"sha256":"{}"}},"download":"https://r2/x"{patch}}}"#,
				"a".repeat(64)
			)
		};
		let patch = |format: &str, size: &str, sha: &str| {
			format!(
				r#","patch":{{"format":"{format}","from":"f","from_sha256":"{}","size":{size},"sha256":"{sha}","url":"https://r2/p"}}"#,
				"b".repeat(64)
			)
		};
		let offer =
			parse_offer(body(&patch("tree", "7", &"C".repeat(64))).as_bytes()).expect("offer");
		assert_eq!(
			offer.patch,
			Some(Patch {
				from:   String::from("f"),
				size:   7,
				sha256: "c".repeat(64),
				url:    String::from("https://r2/p"),
			})
		);
		assert_eq!(offer.download_size(), 7);
		// Patches Tern can't use leave the build as it is: downloaded whole.
		for unusable in [
			patch("file", "7", &"c".repeat(64)),
			patch("tree", "\"7\"", &"c".repeat(64)),
			patch("tree", "7", "abc"),
			String::from(r#","patch":null"#),
		] {
			let offer = parse_offer(body(&unusable).as_bytes()).expect("offer");
			assert_eq!(offer.patch, None, "{unusable}");
			assert_eq!(offer.download_size(), 3);
		}
	}
}
