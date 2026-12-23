//! What a node reports about itself, and what that lets it reach.
//!
//! The library sends a whole snapshot, `{"status": <what `tailscale status
//! --json` prints>, "error": "…"}`, once at start and after every change.
//! [`Snapshot`] reads it into a [`Status`]; [`Current`] is the latest one
//! with the addresses its node reaches.

use std::{net::IpAddr, sync::Arc};

use serde_json::Value;
use stencil_hash::HashSet;
use stencil_net::{
	overlay::Reach,
	tailscale::{self, Node},
};

/// Where a node stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
	/// Starting, or reconnecting to the tailnet it has a login for.
	#[default]
	Starting,
	/// Signed out, or its key expired: [`Status::url`] is where to sign in
	/// once the control server has given one.
	SignIn,
	/// Signed in, but an administrator of the tailnet has to approve this
	/// device.
	Approval,
	/// In the tailnet: its peers can be reached.
	Running,
}

/// A node's status: a snapshot, replaced as a whole on every change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
	/// Where the node stands.
	pub state:   State,
	/// Where to sign in, once known.
	pub url:     Option<String>,
	/// The tailnet's name, else its `MagicDNS` suffix; empty until known.
	pub tailnet: String,
	/// Whose node this is: the login that signed it in.
	pub login:   String,
	/// What the device is called in the tailnet.
	pub name:    String,
	/// The node's own tailnet addresses.
	pub addrs:   Vec<IpAddr>,
	/// The other nodes of the tailnet, by name.
	pub peers:   Vec<Node>,
	/// The node's last error, if it has one.
	pub error:   Option<String>,
}

/// A status as the library sent it: the [`Status`] and the one fact about
/// the node's login that is not part of it.
#[derive(Debug, PartialEq, Eq)]
pub struct Snapshot {
	/// The status.
	pub status:        Status,
	/// Whether a login is saved: the node starts up in that tailnet by itself.
	pub have_node_key: bool,
}

impl Snapshot {
	/// Reads the library's snapshot `json`.
	pub fn parse(json: &str) -> Result<Self, serde_json::Error> {
		serde_json::from_str::<Value>(json).map(|wire| Self::of(&wire))
	}

	/// Reads the snapshot `wire`; what it lacks is empty.
	fn of(wire: &Value) -> Self {
		let status = &wire["status"];
		let own = &status["Self"];
		let state = match text(&status["BackendState"]).unwrap_or_default() {
			"Running" if own["Expired"].as_bool() == Some(true) => State::SignIn,
			"Running" => State::Running,
			"NeedsLogin" => State::SignIn,
			"NeedsMachineAuth" => State::Approval,
			_ => State::Starting,
		};
		let tailnet = text(&status["CurrentTailnet"]["Name"])
			.or_else(|| text(&status["CurrentTailnet"]["MagicDNSSuffix"]))
			.or_else(|| text(&status["MagicDNSSuffix"]))
			.unwrap_or_default();
		let login = own["UserID"]
			.as_u64()
			.and_then(|id| text(&status["User"][id.to_string()]["LoginName"]))
			.unwrap_or_default();
		let name = text(&own["DNSName"])
			.and_then(|dns| dns.split('.').next())
			.filter(|label| !label.is_empty())
			.or_else(|| text(&own["HostName"]))
			.unwrap_or_default();
		let mut addrs = addresses(&status["TailscaleIPs"]);
		if addrs.is_empty() {
			addrs = addresses(&own["TailscaleIPs"]);
		}
		Self {
			status:        Status {
				state,
				url: text(&status["AuthURL"])
					.filter(|_| state == State::SignIn)
					.map(str::to_owned),
				tailnet: tailnet.to_owned(),
				login: login.to_owned(),
				name: name.to_owned(),
				addrs,
				peers: tailscale::nodes(status),
				error: text(&wire["error"]).map(str::to_owned),
			},
			have_node_key: status["HaveNodeKey"].as_bool().unwrap_or(false),
		}
	}
}

/// The string `value` holds, unless it is empty.
fn text(value: &Value) -> Option<&str> {
	value.as_str().filter(|text| !text.is_empty())
}

/// The addresses in the JSON array `value`.
fn addresses(value: &Value) -> Vec<IpAddr> {
	value.as_array().map_or_default(|list| {
		list
			.iter()
			.filter_map(|ip| ip.as_str()?.parse().ok())
			.collect()
	})
}

/// The latest status of a node and what it reaches.
///
/// Datagrams are asked about one by one ([`Current::reaches`]), so the
/// addresses are a set, built once per change.
#[derive(Debug, Default)]
pub struct Current {
	/// The status.
	pub status:    Arc<Status>,
	/// Whether the status said a login is saved.
	have_node_key: bool,
	/// The addresses of the node and its peers, while the node runs.
	have:          HashSet<IpAddr>,
	/// Whether the node ran, at any time since it was opened.
	ran:           bool,
	/// Whether every tailnet address may be the node's: it is starting up
	/// for the first time, in a tailnet it has a login for and without a
	/// failure to report, and what connects meanwhile has to wait for it
	/// instead of leaving by the system's network.
	starting:      bool,
}

impl Current {
	/// The node's current state, from `snapshot`, after it `ran` or not.
	fn new(snapshot: Snapshot, ran: bool) -> Self {
		let Snapshot { status, have_node_key } = snapshot;
		let running = status.state == State::Running;
		let have = if running {
			status
				.peers
				.iter()
				.flat_map(|peer| &peer.ips)
				.chain(&status.addrs)
				.map(|ip| ip.to_canonical())
				.collect()
		} else {
			HashSet::default()
		};
		let ran = ran || running;
		Self {
			starting: !ran
				&& status.state == State::Starting
				&& have_node_key
				&& status.error.is_none(),
			status: Arc::new(status),
			have_node_key,
			have,
			ran,
		}
	}

	/// Replaces the state with `snapshot`'s; whether its [`Status`] differs
	/// from the one before.
	pub fn apply(&mut self, snapshot: Snapshot) -> bool {
		let differs = *self.status != snapshot.status;
		if differs || self.have_node_key != snapshot.have_node_key {
			*self = Self::new(snapshot, self.ran);
		}
		differs
	}

	/// How `ip` stands to the node: [`Reach::Yes`] for an address of its
	/// own or a peer's while it runs; [`Reach::Maybe`] for any tailnet
	/// address while it is starting up for the first time; else
	/// [`Reach::No`].
	pub fn reaches(&self, ip: IpAddr) -> Reach {
		let ip = ip.to_canonical();
		if self.have.contains(&ip) {
			Reach::Yes
		} else if self.starting && tailscale::is_tailnet(ip) {
			Reach::Maybe
		} else {
			Reach::No
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The snapshot of `status` with the node's `error`.
	fn snapshot(status: &str, error: &str) -> Snapshot {
		let wire = format!(r#"{{"status":{status},"error":{}}}"#, Value::from(error));
		Snapshot::parse(&wire).unwrap()
	}

	fn ip(text: &str) -> IpAddr {
		text.parse().unwrap()
	}

	#[test]
	fn signed_out_node_waits_for_a_link() {
		let waiting = snapshot(
			r#"{"BackendState":"NeedsLogin","HaveNodeKey":false,"AuthURL":"https://login.example/a/1",
				"TailscaleIPs":null,"Self":{"HostName":"pixel","DNSName":"","UserID":0},
				"Health":["not logged in"],"MagicDNSSuffix":"","CurrentTailnet":null,
				"Peer":null,"User":null}"#,
			"",
		);
		assert_eq!(waiting.status.state, State::SignIn);
		assert_eq!(waiting.status.url.as_deref(), Some("https://login.example/a/1"));
		assert_eq!(waiting.status.name, "pixel");
		assert!(waiting.status.tailnet.is_empty() && waiting.status.login.is_empty());
		assert!(waiting.status.peers.is_empty() && waiting.status.addrs.is_empty());
		assert_eq!(waiting.status.error, None);
		assert!(!waiting.have_node_key);

		let asking = snapshot(r#"{"BackendState":"NeedsLogin","AuthURL":""}"#, "");
		assert_eq!(asking.status.state, State::SignIn);
		assert_eq!(asking.status.url, None);
	}

	#[test]
	fn expired_key_asks_to_sign_in_again() {
		let expired = snapshot(
			r#"{"BackendState":"Running","HaveNodeKey":true,"AuthURL":"",
				"TailscaleIPs":["100.97.1.2"],
				"Self":{"DNSName":"pixel.tail1234.ts.net.","UserID":7,"Expired":true},
				"CurrentTailnet":{"Name":"me@example.com"},
				"User":{"7":{"LoginName":"me@example.com"}}}"#,
			"",
		);
		assert_eq!(expired.status.state, State::SignIn);
		assert_eq!(expired.status.url, None);
		assert_eq!(expired.status.login, "me@example.com");
		assert!(expired.have_node_key);
		let mut current = Current::default();
		current.apply(expired);
		assert_eq!(current.reaches(ip("100.97.1.9")), Reach::No, "an expired node reaches nothing");
	}

	#[test]
	fn machine_authorization_is_approval() {
		let held = snapshot(
			r#"{"BackendState":"NeedsMachineAuth","HaveNodeKey":true,"AuthURL":"https://x/y",
				"TailscaleIPs":["100.97.1.2","fd7a:115c:a1e0::2"],
				"Self":{"DNSName":"pixel.tail1234.ts.net.","UserID":7},
				"MagicDNSSuffix":"tail1234.ts.net",
				"CurrentTailnet":{"Name":"","MagicDNSSuffix":"tail1234.ts.net"}}"#,
			"",
		);
		assert_eq!(held.status.state, State::Approval);
		assert_eq!(held.status.url, None, "the link belongs to signing in");
		assert_eq!(held.status.tailnet, "tail1234.ts.net");
		assert_eq!(held.status.name, "pixel");
		assert_eq!(held.status.addrs, [ip("100.97.1.2"), ip("fd7a:115c:a1e0::2")]);
	}

	#[test]
	fn running_node_lists_its_peers() {
		let running = snapshot(
			r#"{"BackendState":"Running","HaveNodeKey":true,"AuthURL":"",
				"TailscaleIPs":["100.97.1.2"],
				"Self":{"HostName":"pixel","DNSName":"pixel.tail1234.ts.net.","UserID":7,
					"Online":true,"TailscaleIPs":["100.97.1.2"]},
				"CurrentTailnet":{"Name":"example.com","MagicDNSSuffix":"tail1234.ts.net"},
				"Peer":{
					"nodekey:aa":{"ID":"n1","HostName":"spark","DNSName":"spark.tail1234.ts.net.",
						"OS":"linux","UserID":7,"TailscaleIPs":["100.97.1.5","fd7a:115c:a1e0::5"],
						"Online":true,"sshHostKeys":["ssh-ed25519 AAAA"]},
					"nodekey:bb":{"ID":"n2","HostName":"galaxy","DNSName":"galaxy.tail1234.ts.net.",
						"OS":"android","UserID":8,"TailscaleIPs":["100.97.1.6"],"Online":false}},
				"User":{"7":{"LoginName":"me@example.com"},"8":{"LoginName":"you@example.com"}}}"#,
			"dial tcp: lookup failed",
		);
		let status = &running.status;
		assert_eq!(status.state, State::Running);
		assert_eq!(status.url, None);
		assert_eq!(status.tailnet, "example.com");
		assert_eq!(status.login, "me@example.com");
		assert_eq!(status.name, "pixel");
		assert_eq!(status.addrs, [ip("100.97.1.2")]);
		assert_eq!(status.error.as_deref(), Some("dial tcp: lookup failed"));
		let names: Vec<_> = status.peers.iter().map(|peer| peer.name.as_str()).collect();
		assert_eq!(names, ["galaxy", "spark"]);
		let spark = &status.peers[1];
		assert_eq!(spark.ips, [ip("100.97.1.5"), ip("fd7a:115c:a1e0::5")]);
		assert_eq!(spark.ssh, ["ssh-ed25519 AAAA"]);
		assert!(spark.online && !status.peers[0].online);

		let mut current = Current::default();
		assert!(current.apply(running));
		assert_eq!(current.reaches(ip("100.97.1.5")), Reach::Yes);
		assert_eq!(current.reaches(ip("fd7a:115c:a1e0::5")), Reach::Yes);
		assert_eq!(
			current.reaches(ip("::ffff:100.97.1.6")),
			Reach::Yes,
			"mapped forms are the same address"
		);
		assert_eq!(current.reaches(ip("100.97.1.2")), Reach::Yes, "its own address");
		assert_eq!(
			current.reaches(ip("100.97.1.77")),
			Reach::No,
			"a running node reaches its peers and itself only"
		);
		assert_eq!(current.reaches(ip("192.168.1.5")), Reach::No);
	}

	#[test]
	fn same_status_is_not_a_change() {
		let json = r#"{"BackendState":"NeedsLogin","AuthURL":"https://x/y"}"#;
		let mut current = Current::default();
		assert!(current.apply(snapshot(json, "")));
		let before = Arc::clone(&current.status);
		assert!(!current.apply(snapshot(json, "")));
		assert!(Arc::ptr_eq(&before, &current.status));
		assert!(current.apply(snapshot(json, "boom")));
	}

	#[test]
	fn starting_node_with_a_login_claims_the_tailnet() {
		let mut current = Current::default();
		let starting = r#"{"BackendState":"Starting","HaveNodeKey":true}"#;
		assert!(!current.apply(snapshot(starting, "")), "starting is the default state");
		assert_eq!(current.reaches(ip("100.64.0.9")), Reach::Maybe);
		assert_eq!(current.reaches(ip("fd7a:115c:a1e0::9")), Reach::Maybe);
		assert_eq!(current.reaches(ip("::ffff:100.127.0.1")), Reach::Maybe);
		assert_eq!(current.reaches(ip("100.128.0.1")), Reach::No, "outside 100.64.0.0/10");
		assert_eq!(current.reaches(ip("10.0.0.1")), Reach::No);

		current.apply(snapshot(r#"{"BackendState":"Starting","HaveNodeKey":false}"#, ""));
		assert_eq!(
			current.reaches(ip("100.64.0.9")),
			Reach::No,
			"no login saved: nothing to wait for"
		);

		current.apply(snapshot(starting, ""));
		current.apply(snapshot(r#"{"BackendState":"NeedsLogin","HaveNodeKey":true}"#, ""));
		assert_eq!(
			current.reaches(ip("100.64.0.9")),
			Reach::No,
			"a login that needs doing again waits for nobody"
		);
	}

	#[test]
	fn node_that_failed_or_ran_before_claims_no_tailnet_address() {
		let starting = r#"{"BackendState":"Starting","HaveNodeKey":true}"#;
		let mut current = Current::default();
		current.apply(snapshot(starting, "backend failed"));
		assert_eq!(
			current.reaches(ip("100.64.0.9")),
			Reach::No,
			"a node that cannot start claims nothing"
		);
		current.apply(snapshot(starting, ""));
		assert_eq!(current.reaches(ip("100.64.0.9")), Reach::Maybe, "the failure passed");

		current.apply(snapshot(
			r#"{"BackendState":"Running","HaveNodeKey":true,"TailscaleIPs":["100.97.1.2"]}"#,
			"",
		));
		current.apply(snapshot(starting, ""));
		assert_eq!(
			current.reaches(ip("100.64.0.9")),
			Reach::No,
			"reconnecting after it ran is no first start"
		);
	}

	#[test]
	fn malformed_snapshot_is_an_error() {
		assert!(Snapshot::parse("{").is_err());
	}
}
