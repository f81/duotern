//! The access policy: which authenticated identity may act as which local
//! user. Denies by default.
//!
//! A server reads it from [`POLICY_FILE`] in its state directory; each
//! `[[allow]]` names an identity, optionally the method that must have
//! verified it, and the users it may act as:
//!
//! ```toml
//! # Tailscale identities count (see below).
//! tailscale = true
//!
//! # alice's Tailscale login is the local user alice.
//! [[allow]]
//! method = "tailscale"
//! identity = "alice@github"
//! users = ["alice"]
//!
//! # Any key in a user's own ~/.ssh/authorized_keys logs in as that user
//! # (every user but root: "*" never matches root).
//! [[allow]]
//! method = "ssh-key"
//! identity = "*"
//! users = ["*"]
//!
//! # This key may act as root (it must also be in root's authorized_keys).
//! [[allow]]
//! method = "ssh-key"
//! identity = "SHA256:qkBSm3pQ0yH0M0Z8n4y5c5b9ZrWm0Zp0n5b6Q1a2b3c"
//! users = ["root"]
//! ```
//!
//! An SSH key's identity is its `SHA256:` fingerprint; a Tailscale peer's
//! is its login (`user@github`, whatever its case: logins are e-mail
//! addresses and GitHub names), or its first tag (`tag:ci`) for tagged
//! nodes — never the node's name. The first user a matching rule names
//! explicitly is the default when a client names none.
//!
//! A user's own service has no file: its built-in policy lets in the keys of
//! the user's own `authorized_keys` ([`Policy::own_keys`]), and, when the
//! user lets their Tailscale devices in, the nodes of the tailnet login this
//! machine's own node belongs to ([`Policy::own_devices`]), acting as that
//! user. Which connections may claim a Tailscale identity at all stays the
//! server's decision, as for a file's `tailscale = true`.
//!
//! Rules are checked against the account the name resolves to: its
//! canonical name must be the one asked for, and `*` never admits an
//! account with uid 0 however it is spelled (`root`, `toor`, …).
//!
//! One top-level switch, off by default:
//!
//! ```toml
//! # Tailscale identities count at all (the server decides which
//! # connections may claim one: those arriving on the Tailscale interface).
//! tailscale = true
//! ```
//!
//! Any other top-level key is the embedding application's: [`Policy::parse`]
//! hands them back for it to check, so that a typo is still an error.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use stencil_i18n::tr;

/// The policy's file name in a server's state directory.
pub const POLICY_FILE: &str = "access.toml";

/// The policy file.
#[derive(Debug, Default, Deserialize)]
struct File {
	/// Whether Tailscale identities are accepted at all.
	#[serde(default)]
	tailscale: bool,
	/// Its rules.
	#[serde(default)]
	allow:     Vec<Rule>,
	/// The other top-level keys, the application's.
	#[serde(flatten)]
	rest:      toml::Table,
}

/// How an identity was verified (also on the wire of
/// [`proof::join`](crate::proof::join)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, Deserialize)]
pub enum Method {
	/// A signature by an SSH key the acting user's `authorized_keys` lists.
	SshKey,
	/// The Tailscale login of the connecting node, from Tailscale's `whois`.
	Tailscale,
	/// A mesh node's key: a machine, not a person, which no rule names.
	Node,
}

/// Whether the account a login acts as is the superuser, whom `users =
/// ["*"]` never admits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Privilege {
	/// An account with uid 0, whatever its name.
	Root,
	/// Any other account (on Windows every one: a user service serves its
	/// own account alone).
	User,
}

impl Privilege {
	/// The privilege of the account with `uid`.
	#[cfg(unix)]
	pub const fn of(uid: libc::uid_t) -> Self {
		if uid == 0 { Self::Root } else { Self::User }
	}
}

/// How a rule names a method.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum MethodName {
	/// [`Method::SshKey`].
	SshKey,
	/// [`Method::Tailscale`].
	Tailscale,
}

/// One `[[allow]]`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
	/// The method that must have verified the identity; any when unset.
	method:   Option<MethodName>,
	/// The identity, or `*` for any.
	identity: String,
	/// Users it may act as; `*` for any but root.
	users:    Vec<String>,
}

impl Rule {
	/// Whether the rule speaks of `principal` verified by `method`.
	fn matches(&self, method: Method, principal: &str) -> bool {
		let method_ok = match self.method {
			None => true,
			Some(MethodName::SshKey) => method == Method::SshKey,
			Some(MethodName::Tailscale) => method == Method::Tailscale,
		};
		let same = if method == Method::Tailscale {
			self.identity.eq_ignore_ascii_case(principal)
		} else {
			self.identity == principal
		};
		method_ok && method != Method::Node && (self.identity == "*" || same)
	}

	/// Whether the rule lets its identity act as the account `user` of
	/// `privilege`.
	fn admits(&self, user: &str, privilege: Privilege) -> bool {
		self
			.users
			.iter()
			.any(|u| u == user || (u == "*" && privilege == Privilege::User && user != "root"))
	}
}

/// Where a [`Policy`] came from (for the log: an operator reading why a
/// login was refused needs to know which file to fix).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Origin {
	/// Text handed to [`Policy::parse`].
	#[default]
	Inline,
	/// This file.
	File(PathBuf),
	/// This file, which does not exist (deny-all).
	Missing(PathBuf),
	/// User mode's built-in policy ([`Policy::own_keys`]).
	OwnKeys,
	/// User mode's built-in policy with the nodes of this Tailscale login
	/// ([`Policy::own_devices`]).
	OwnDevices(String),
}

/// Who may act as whom.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
	/// The rules, in file order.
	rules:     Vec<Rule>,
	/// Tailscale identities count.
	tailscale: bool,
	/// Where it came from.
	origin:    Origin,
}

impl Policy {
	/// Parses a policy file's text, and returns it with the top-level keys
	/// it does not know, for the caller to check: every one it does not
	/// know either must be an error (a typo must not silently drop a
	/// restriction).
	///
	/// # Errors
	/// When it is not TOML of this shape (unknown keys in a rule included).
	pub fn parse(text: &str) -> Result<(Self, toml::Table), String> {
		let file: File = toml::from_str(text).map_err(|e| e.to_string())?;
		let policy =
			Self { rules: file.allow, tailscale: file.tailscale, origin: Origin::Inline };
		Ok((policy, file.rest))
	}

	/// The policy at `path` and its unknown top-level keys ([`Policy::parse`]);
	/// an empty (deny-all) one when the file does not exist.
	///
	/// # Errors
	/// When it exists but cannot be read or parsed.
	pub fn load(path: &Path) -> Result<(Self, toml::Table), String> {
		let _span = tracing::debug_span!("remote_policy_load", path = %path.display()).entered();
		match std::fs::read_to_string(path) {
			Ok(text) => {
				let (policy, rest) = Self::parse(&text)
					.map_err(|e| tr!("paths.error", path = path.display().to_string(), error = e))?;
				Ok((Self { origin: Origin::File(path.to_owned()), ..policy }, rest))
			},
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((
				Self { origin: Origin::Missing(path.to_owned()), ..Self::default() },
				toml::Table::new(),
			)),
			Err(error) => {
				Err(tr!("paths.error", path = path.display().to_string(), error = error.to_string()))
			},
		}
	}

	/// User mode's policy without a file: any key in `user`'s own
	/// `authorized_keys` acts as `user`, root included (the rule names
	/// `user`; only `users = ["*"]` never admits root): root's own service
	/// lets root's own keys in, as `sshd` does by default.
	pub fn own_keys(user: &str) -> Self {
		Self {
			rules: vec![Rule {
				method:   Some(MethodName::SshKey),
				identity: String::from("*"),
				users:    vec![user.to_owned()],
			}],
			origin: Origin::OwnKeys,
			..Self::default()
		}
	}

	/// [`own_keys`](Self::own_keys) that also lets the Tailscale identity
	/// `login`, the login this machine's own node belongs to, act as `user`:
	/// the owner's other devices, as the owner (Tailscale identities count
	/// with it). A tagged node's identity is its tag, never a login, so no
	/// tagged node matches; and a `login` that is empty, the wildcard or a
	/// tag adds nothing (the policy stays [`own_keys`](Self::own_keys)'s).
	pub fn own_devices(user: &str, login: &str) -> Self {
		let mut policy = Self::own_keys(user);
		if login.is_empty() || login == "*" || login.starts_with("tag:") {
			return policy;
		}
		policy.rules.push(Rule {
			method:   Some(MethodName::Tailscale),
			identity: login.to_owned(),
			users:    vec![user.to_owned()],
		});
		policy.tailscale = true;
		policy.origin = Origin::OwnDevices(login.to_owned());
		policy
	}

	/// Whether it has no active rule (or none naming a user): every login
	/// is refused.
	pub fn is_empty(&self) -> bool {
		self.rules.iter().all(|r| r.users.is_empty())
	}

	/// Where it came from.
	pub const fn origin(&self) -> &Origin {
		&self.origin
	}

	/// Where it came from and how many rules it has, for the log, e.g.
	/// `/etc/app/access.toml (no [[allow]] rules: every login is refused)`.
	pub fn describe(&self) -> String {
		let rules = || match self.rules.len() {
			_ if self.is_empty() => tr!("policy.no_rules", directive = "[[allow]]"),
			1 => tr!("policy.one_rule", directive = "[[allow]]"),
			n => tr!("policy.rules", count = n, directive = "[[allow]]"),
		};
		match &self.origin {
			Origin::Inline => tr!("policy.inline", rules = rules()),
			Origin::File(path) => {
				tr!("policy.file", path = path.display().to_string(), rules = rules())
			},
			Origin::Missing(path) => {
				tr!("policy.missing", path = path.display().to_string())
			},
			Origin::OwnKeys => {
				tr!("policy.own_keys", file = "authorized_keys")
			},
			Origin::OwnDevices(login) => {
				tr!("policy.own_devices", file = "authorized_keys", login = login.as_str())
			},
		}
	}

	/// Whether Tailscale identities are accepted at all.
	pub const fn tailscale(&self) -> bool {
		self.tailscale
	}

	/// Whether `principal`, verified by `method`, may act as the account
	/// named `user` of `privilege` (the resolved account: `*` never admits
	/// root).
	pub fn allows(&self, method: Method, principal: &str, user: &str, privilege: Privilege) -> bool {
		self
			.rules
			.iter()
			.any(|r| r.matches(method, principal) && r.admits(user, privilege))
	}

	/// The user `principal` acts as when the client names none: the first
	/// user a matching rule names explicitly.
	pub fn default_user(&self, method: Method, principal: &str) -> Option<&str> {
		self
			.rules
			.iter()
			.filter(|r| r.matches(method, principal))
			.flat_map(|r| r.users.iter())
			.map(String::as_str)
			.find(|&u| u != "*")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The module docs' example.
	const EXAMPLE: &str = r#"
		[[allow]]
		method = "tailscale"
		identity = "alice@github"
		users = ["alice"]

		[[allow]]
		method = "ssh-key"
		identity = "*"
		users = ["*"]

		[[allow]]
		method = "ssh-key"
		identity = "SHA256:root-key"
		users = ["root"]
	"#;

	#[test]
	fn the_policy_maps_identities_to_users_and_denies_the_rest() {
		let (policy, _) = Policy::parse(EXAMPLE).expect("parses");
		assert!(policy.allows(Method::Tailscale, "alice@github", "alice", Privilege::User));
		assert!(
			!policy.allows(Method::Tailscale, "alice@github", "can", Privilege::User),
			"only the users named"
		);
		assert!(
			!policy.allows(Method::Tailscale, "someone@github", "someone", Privilege::User),
			"unknown logins are denied"
		);
		assert!(
			policy.allows(Method::Tailscale, "Alice@GitHub", "alice", Privilege::User),
			"logins in another case are the same login"
		);
		assert!(
			!policy.allows(Method::SshKey, "sha256:ROOT-KEY", "root", Privilege::Root),
			"fingerprints are case-sensitive"
		);
		assert!(
			policy.allows(Method::SshKey, "SHA256:any", "can", Privilege::User),
			"any authorized key, any user"
		);
		assert!(
			!policy.allows(Method::SshKey, "SHA256:any", "root", Privilege::Root),
			"* is never root"
		);
		assert!(
			policy.allows(Method::SshKey, "SHA256:root-key", "root", Privilege::Root),
			"root with its explicit key"
		);
		assert!(
			!policy.allows(Method::Tailscale, "SHA256:root-key", "root", Privilege::Root),
			"…verified the named way"
		);
		assert!(
			!policy.allows(Method::Node, "can", "can", Privilege::User),
			"node keys are never people"
		);
		assert!(!policy.tailscale(), "Tailscale stays off unless switched on");
		assert_eq!(policy.default_user(Method::Tailscale, "alice@github"), Some("alice"));
		assert_eq!(policy.default_user(Method::SshKey, "SHA256:root-key"), Some("root"));
		assert_eq!(policy.default_user(Method::SshKey, "SHA256:any"), None);
	}

	#[test]
	fn unknown_top_level_keys_are_handed_back_and_rules_reject_theirs() {
		let (policy, rest) = Policy::parse("tailscale = true\npam = \"optional\"\n").expect("parses");
		assert!(policy.tailscale());
		assert_eq!(rest.len(), 1);
		assert_eq!(rest.get("pam").and_then(toml::Value::as_str), Some("optional"));
		let (_, rest) = Policy::parse(EXAMPLE).expect("parses");
		assert!(rest.is_empty(), "the policy's own keys stay its own");
		assert!(
			Policy::parse("[[allow]]\nidentity = \"*\"\nuser = [\"can\"]\n").is_err(),
			"`user` is not `users`"
		);
		assert!(
			Policy::parse("[[allow]]\nmethod = \"password\"\nidentity = \"*\"\nusers = []\n").is_err()
		);
		let dir = tempfile::tempdir().expect("tmp");
		let (none, rest) = Policy::load(&dir.path().join(POLICY_FILE)).expect("missing is fine");
		assert!(none.is_empty() && rest.is_empty(), "a missing file admits nobody");
	}

	#[test]
	fn wildcards_never_admit_uid_0_by_any_name() {
		let (policy, _) = Policy::parse(EXAMPLE).expect("parses");
		assert!(
			!policy.allows(Method::SshKey, "SHA256:any", "toor", Privilege::Root),
			"a uid-0 alias is root"
		);
		let (toor, _) =
			Policy::parse("[[allow]]\nidentity = \"SHA256:k\"\nusers = [\"toor\"]\n").expect("parses");
		assert!(
			toor.allows(Method::SshKey, "SHA256:k", "toor", Privilege::Root),
			"named explicitly, it may"
		);
	}

	#[test]
	fn own_devices_add_the_owners_login_to_the_own_keys() {
		let alone = Policy::own_keys("can");
		assert!(!alone.tailscale(), "Tailscale identities do not count without the devices");
		assert!(!alone.allows(Method::Tailscale, "can@github", "can", Privilege::User));
		let with = Policy::own_devices("can", "can@github");
		assert!(with.tailscale(), "…and count with them");
		assert!(with.allows(Method::Tailscale, "can@github", "can", Privilege::User));
		assert!(
			with.allows(Method::Tailscale, "Can@GitHub", "can", Privilege::User),
			"a login in another case is the same login"
		);
		assert!(
			!with.allows(Method::Tailscale, "other@github", "can", Privilege::User),
			"another login is not the owner"
		);
		assert!(
			!with.allows(Method::Tailscale, "tag:ci", "can", Privilege::User),
			"a tagged node is not the owner"
		);
		assert!(
			!with.allows(Method::Tailscale, "can@github", "other", Privilege::User),
			"only as the owner"
		);
		assert!(
			!with.allows(Method::Tailscale, "can@github", "root", Privilege::Root),
			"the owner's devices are not root"
		);
		assert_eq!(with.default_user(Method::Tailscale, "can@github"), Some("can"));
		assert_eq!(with.default_user(Method::Tailscale, "other@github"), None);
		assert!(with.allows(Method::SshKey, "SHA256:x", "can", Privilege::User), "the keys stay");
		assert!(with.describe().contains("can@github"), "{}", with.describe());
		assert!(!alone.describe().contains("github"), "{}", alone.describe());
		assert_ne!(with.describe(), alone.describe());
		for login in ["", "*", "tag:ci"] {
			assert_eq!(
				Policy::own_devices("can", login),
				alone,
				"{login:?} names no owner: nothing is added (a wildcard would admit everyone)"
			);
		}
	}

	#[test]
	fn user_mode_admits_own_keys_only_as_its_user_root_included() {
		let mine = Policy::own_keys("can");
		assert!(mine.allows(Method::SshKey, "SHA256:x", "can", Privilege::User));
		assert!(!mine.allows(Method::SshKey, "SHA256:x", "other", Privilege::User));
		assert!(!mine.allows(Method::SshKey, "SHA256:x", "root", Privilege::Root));
		assert!(!mine.allows(Method::Tailscale, "can@github", "can", Privilege::User));
		let root = Policy::own_keys("root");
		assert!(root.allows(Method::SshKey, "SHA256:x", "root", Privilege::Root));
		assert!(
			!root.allows(Method::SshKey, "SHA256:x", "toor", Privilege::Root),
			"not a uid-0 alias"
		);
	}
}
