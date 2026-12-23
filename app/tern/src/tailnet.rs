//! The tailnets this process is a node of.
//!
//! Tern embeds Tailscale's own client ([`stencil_tailnet`]) and joins each
//! tailnet its user signs in to as a device of its own, with no Tailscale
//! app and no VPN slot. A node lives as long as the process, whichever
//! window asked for it, so the nodes are kept here, apart from any window:
//! [`sign_in`] adds one, [`restore`] opens again at launch every one signed
//! in to before, [`sign_out`] removes one. Each node keeps its state in a
//! folder of its own, named by a number that is never given to another
//! while a folder of that number exists; on Android that is the app's
//! `no_backup` folder, because a node's private key must never be restored
//! onto another device.
//!
//! Every node is an overlay of [`stencil_net`] while it is open
//! ([`stencil_net::overlay`]): datagrams for its peers go through it, not
//! the system's network. Opening a node, signing out and deleting its
//! folder run on worker threads, so no call here waits for them; a node
//! being opened shows as an account that is starting ([`State::Starting`]).
//! The window follows the nodes by the [`Wake`] it gave: it wakes when one
//! changes. A connection to a tailnet's computer waits until the nodes are
//! up ([`settled`]).
//!
//! The sign-in flow the windows draw is [`crate::view::tailnet`].

use std::{
	cell::RefCell,
	fs, io,
	net::IpAddr,
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};

use parking_lot::Mutex;
use stencil_i18n::tr;
use stencil_net::{
	overlay::{self, Overlay},
	tailscale::Node,
};
use stencil_tailnet::{Config, State, Status, Tailnet};
use stencil_thread::{Builder, Qos, Wake};
use tokio::sync::Notify;

/// The file in a node's folder that says its user signed in: a folder
/// without it holds a sign-in that was never finished and is deleted at
/// launch.
const SIGNED_IN: &str = "signed-in";
/// What the node's device is called to Tailscale's apps.
const APP: &str = "Tern";
/// The environment variable that names another control server than
/// Tailscale's own.
const CONTROL_ENV: &str = "TERN_TAILNET_CONTROL_URL";
/// The longest [`settled`] waits: a node that is up later has no network, or
/// no control server.
const STARTUP: Duration = Duration::from_secs(4);

/// A tailnet this process signed in to.
#[derive(Clone, Debug)]
pub struct Account {
	/// The number of its folder, which names it.
	pub id:     u32,
	/// What its node reports: where its sign-in stands, who it belongs to,
	/// its computers.
	pub status: Arc<Status>,
}

/// A computer of an account's tailnet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
	/// The account whose tailnet it is on.
	pub account: u32,
	/// What the tailnet says about it.
	pub node:    Node,
}

/// The process's nodes.
struct Nodes {
	/// Whether [`restore`] ran.
	restored: bool,
	/// Every account, in the order added.
	entries:  Vec<Entry>,
}

/// One account.
struct Entry {
	/// Its folder's number.
	id:      u32,
	/// Its node, once opened.
	node:    Option<Arc<Tailnet>>,
	/// What the node was added to [`overlay`] as.
	overlay: Option<Arc<dyn Overlay>>,
	/// What it reports while it has no node: starting, or why it could not.
	pending: Arc<Status>,
	/// Whether a worker is still opening its node.
	opening: bool,
	/// Whether its folder says the user signed in ([`SIGNED_IN`]).
	marked:  bool,
	/// Signed out while its node opened: the opener closes and deletes it.
	gone:    bool,
}

impl Entry {
	/// An account whose node a worker is opening.
	fn opening(id: u32, marked: bool) -> Self {
		Self {
			id,
			node: None,
			overlay: None,
			pending: Arc::new(Status::default()),
			opening: true,
			marked,
			gone: false,
		}
	}
}

/// The registry.
static NODES: Mutex<Nodes> = Mutex::new(Nodes { restored: false, entries: Vec::new() });
/// Notified when a node changed, for [`settled`].
static CHANGED: Notify = Notify::const_new();

thread_local! {
	/// The accounts a scenario staged on this thread in place of the
	/// process's nodes (headless windows, which have no library): while
	/// there are some, no node is opened, signed out or looked at.
	static STAGED: RefCell<Option<Vec<Account>>> = const { RefCell::new(None) };
}

/// Replaces the accounts with `accounts`, which no node backs, on this
/// thread: what a scenario shows ([`crate::view::tailnet`]).
pub fn stage(accounts: Vec<Account>) {
	STAGED.with_borrow_mut(|staged| *staged = Some(accounts));
}

/// Whether this thread's accounts are staged ([`stage`]).
pub fn is_staged() -> bool {
	STAGED.with_borrow(Option::is_some)
}

/// Ends the staging on this thread: what a scenario staged lives as long
/// as its window.
pub fn unstage() {
	STAGED.with_borrow_mut(|staged| *staged = None);
}

/// Whether this build has the library that makes a node, or a scenario
/// stages the accounts.
pub fn available() -> bool {
	is_staged() || stencil_tailnet::available()
}

/// Opens every tailnet the user signed in to before, once per process: the
/// folders are read now, the nodes open on a worker thread. A folder whose
/// sign-in was never finished is deleted. `wake` wakes the window when any
/// of them changes.
pub fn restore(wake: Wake) {
	if !stencil_tailnet::available() {
		return;
	}
	if std::mem::replace(&mut NODES.lock().restored, true) {
		return;
	}
	let Some(root) = root() else {
		tracing::warn!("no folder to restore tailnets from");
		return;
	};
	let (kept, stale): (Vec<u32>, Vec<u32>) = numbered(&root)
		.into_iter()
		.partition(|id| root.join(id.to_string()).join(SIGNED_IN).is_file());
	{
		let mut nodes = NODES.lock();
		for &id in &kept {
			nodes.entries.push(Entry::opening(id, true));
		}
	}
	let spawned = Builder::new("tern-tailnet-restore", Qos::Utility).spawn(move || {
		let _span = tracing::debug_span!("tailnet_restore").entered();
		for id in stale {
			delete(&root.join(id.to_string()));
		}
		for id in kept {
			open(id, &wake);
		}
	});
	if let Err(error) = spawned {
		tracing::warn!(%error, "cannot restore the tailnets");
	}
}

/// The accounts, in the order they were added.
pub fn accounts() -> Vec<Account> {
	if let Some(staged) = STAGED.with_borrow(Clone::clone) {
		return staged;
	}
	let mut nodes = NODES.lock();
	let mut accounts = Vec::new();
	for entry in nodes.entries.iter_mut().filter(|entry| !entry.gone) {
		let status = entry
			.node
			.as_ref()
			.map_or_else(|| Arc::clone(&entry.pending), |node| node.status());
		if signed(&status) && !entry.marked {
			entry.marked = true;
			mark(entry.id);
		}
		accounts.push(Account { id: entry.id, status });
	}
	accounts
}

/// Whether `status` is of a tailnet the user signed in to: it runs, or an
/// admin has yet to approve this device. Signing in is not given up then.
pub const fn signed(status: &Status) -> bool {
	matches!(status.state, State::Running | State::Approval)
}

/// The computers of `accounts` that are up ([`State::Running`]): the
/// systems a person works on (not phones, tablets or televisions), online
/// first, then by name.
pub fn machines(accounts: &[Account]) -> Vec<Machine> {
	let mut machines: Vec<Machine> = accounts
		.iter()
		.filter(|account| account.status.state == State::Running)
		.flat_map(|account| {
			account
				.status
				.peers
				.iter()
				.filter(|node| node.ip.is_some() && is_computer(&node.os))
				.map(|node| Machine { account: account.id, node: node.clone() })
		})
		.collect();
	machines.sort_by_cached_key(|machine| {
		(!machine.node.online, machine.node.name.to_lowercase(), machine.account)
	});
	machines
}

/// Whether a device of operating system `os` (as Tailscale names it) is a
/// computer.
fn is_computer(os: &str) -> bool {
	matches!(
		os.to_ascii_lowercase().as_str(),
		"linux"
			| "macos"
			| "osx"
			| "windows"
			| "freebsd"
			| "openbsd"
			| "netbsd"
			| "dragonfly"
			| "illumos"
			| "solaris"
	)
}

/// Starts signing in to a tailnet in a fresh folder: the account shows at
/// once as starting, its node opens on a worker, and its sign-in link
/// arrives in its status. `wake` wakes the window at every change.
///
/// # Errors
/// When this build has no library, or there is no folder to keep the
/// sign-in in.
pub fn sign_in(wake: Wake) -> Result<u32, String> {
	if let Some(id) = STAGED.with_borrow_mut(|staged| {
		staged.as_mut().map(|staged| {
			let id = staged
				.iter()
				.map(|account| account.id)
				.max()
				.map_or(1, |highest| highest + 1);
			staged.push(Account { id, status: Arc::new(Status::default()) });
			id
		})
	}) {
		return Ok(id);
	}
	if !stencil_tailnet::available() {
		return Err(tr!("tailnet.unavailable").into_owned());
	}
	let root = root().ok_or_else(|| tr!("tailnet.no_folder").into_owned())?;
	let id = {
		let mut nodes = NODES.lock();
		let id = nodes
			.entries
			.iter()
			.map(|entry| entry.id)
			.chain(numbered(&root))
			.max()
			.map_or(1, |highest| highest + 1);
		nodes.entries.push(Entry::opening(id, false));
		id
	};
	let spawned = Builder::new("tern-tailnet-open", Qos::User).spawn(move || open(id, &wake));
	if let Err(error) = spawned {
		NODES.lock().entries.retain(|entry| entry.id != id);
		return Err(error.to_string());
	}
	Ok(id)
}

/// Signs account `id` out, closes its node and deletes its folder, on a
/// worker thread. Giving up a sign-in that never finished takes the same
/// way.
pub fn sign_out(id: u32) {
	if STAGED.with_borrow_mut(|staged| {
		staged
			.as_mut()
			.map(|staged| staged.retain(|account| account.id != id))
			.is_some()
	}) {
		return;
	}
	let (node, overlay, opening) = {
		let mut nodes = NODES.lock();
		let Some(entry) = nodes
			.entries
			.iter_mut()
			.find(|entry| entry.id == id && !entry.gone)
		else {
			return;
		};
		entry.gone = true;
		(entry.node.take(), entry.overlay.take(), entry.opening)
	};
	// First of all: the app closing right after must not find the tailnet
	// signed in at its next launch.
	if let Some(root) = root()
		&& let Err(error) = fs::remove_file(root.join(id.to_string()).join(SIGNED_IN))
		&& error.kind() != io::ErrorKind::NotFound
	{
		tracing::warn!(%error, "cannot forget the sign-in");
	}
	if opening {
		// The opener closes and deletes it when it is done.
		return;
	}
	let spawned = Builder::new("tern-tailnet-out", Qos::Utility).spawn(move || {
		let _span = tracing::debug_span!("tailnet_sign_out", id).entered();
		if let Some(node) = &node
			&& let Err(error) = node.sign_out()
		{
			tracing::warn!(%error, "cannot sign the node out");
		}
		if let Some(overlay) = overlay {
			overlay::remove(&overlay);
		}
		release(id, node);
	});
	if let Err(error) = spawned {
		tracing::warn!(%error, "cannot sign the tailnet out");
	}
}

/// Asks account `id`'s node for a new sign-in link, on a worker thread: its
/// login ran out (an expired key) or was ended elsewhere, and the link
/// arrives in its status. A scenario's staged account has no node to ask.
pub fn renew(id: u32) {
	let Some(node) = node(id) else {
		return;
	};
	let spawned = Builder::new("tern-tailnet-renew", Qos::User).spawn(move || {
		if let Err(error) = node.sign_in() {
			tracing::warn!(%error, "cannot ask for a new sign-in link");
		}
	});
	if let Err(error) = spawned {
		tracing::warn!(%error, "cannot ask for a new sign-in link");
	}
}

/// Tries account `id` again after it failed: a node that could not be opened,
/// or that never came up (it says so for as long as it is open), is opened
/// again on a worker thread, else its login is renewed ([`renew`]). Never
/// makes another account.
pub fn retry(id: u32, wake: Wake) {
	let failed = {
		let mut nodes = NODES.lock();
		nodes
			.entries
			.iter_mut()
			.find(|entry| entry.id == id && !entry.gone && !entry.opening)
			.filter(|entry| {
				entry.node.as_ref().is_none_or(|node| {
					let status = node.status();
					status.state == State::Starting && status.error.is_some()
				})
			})
			.map(|entry| {
				entry.opening = true;
				entry.pending = Arc::new(Status::default());
				(entry.node.take(), entry.overlay.take())
			})
	};
	let Some((node, overlay)) = failed else {
		return renew(id);
	};
	let spawned = Builder::new("tern-tailnet-open", Qos::User).spawn(move || {
		if let Some(overlay) = overlay {
			overlay::remove(&overlay);
		}
		if let Some(node) = node {
			node.close();
		}
		open(id, &wake);
	});
	if let Err(error) = spawned {
		tracing::warn!(%error, "cannot open the tailnet again");
	}
}

/// Account `id`'s node, once it is open.
pub fn node(id: u32) -> Option<Arc<Tailnet>> {
	NODES
		.lock()
		.entries
		.iter()
		.find(|entry| entry.id == id && !entry.gone)
		.and_then(|entry| entry.node.clone())
}

/// Waits until the address `ip` can be reached, for at most [`STARTUP`]: at
/// once when a node that runs has it as a peer's, else until no tailnet the
/// user signed in to is still starting without an error.
///
/// At launch the hosts connect while the nodes open. What is sent to a
/// tailnet's computer before its node is up is lost, and QUIC sends it again
/// only after seconds.
pub async fn settled(ip: IpAddr) {
	let ip = ip.to_canonical();
	let settled = async {
		loop {
			let mut changed = std::pin::pin!(CHANGED.notified());
			changed.as_mut().enable();
			if !starting(ip) {
				return;
			}
			changed.await;
		}
	};
	if tokio::time::timeout(STARTUP, settled).await.is_err() {
		tracing::debug!("a tailnet's node is still not up");
	}
}

/// Whether a connection to `ip` still waits for a node that is starting
/// (and has no error); never when a node that runs has `ip` as a peer's.
fn starting(ip: IpAddr) -> bool {
	let standing: Vec<Option<Arc<Status>>> = NODES
		.lock()
		.entries
		.iter()
		.filter(|entry| entry.marked && !entry.gone)
		.filter_map(|entry| match &entry.node {
			Some(node) => Some(Some(node.status())),
			None => entry.opening.then_some(None),
		})
		.collect();
	waits(&standing, ip)
}

/// Whether a connection to `ip` waits for the nodes, which report `standing`
/// (`None`: still being opened): not when a node that runs has `ip` as a
/// peer's, else while one is being opened or starting with no error.
fn waits(standing: &[Option<Arc<Status>>], ip: IpAddr) -> bool {
	let has = |status: &Status| {
		status.state == State::Running
			&& status
				.peers
				.iter()
				.any(|peer| peer.ips.iter().any(|at| at.to_canonical() == ip))
	};
	if standing.iter().flatten().any(|status| has(status.as_ref())) {
		return false;
	}
	standing.iter().any(|status| match status {
		None => true,
		Some(status) => status.state == State::Starting && status.error.is_none(),
	})
}

/// A node changed.
fn changed(wake: &Wake) {
	CHANGED.notify_waiters();
	wake.wake();
}

/// The app came to the front: the device's network may have changed.
pub fn front() {
	if stencil_tailnet::available() {
		stencil_tailnet::link_changed();
	}
}

/// Opens account `id`'s node (a worker's work) and adds it to the overlays;
/// a node whose account was signed out meanwhile is closed and deleted.
fn open(id: u32, wake: &Wake) {
	let _span = tracing::debug_span!("tailnet_open", id).entered();
	let opened = root()
		.ok_or_else(|| tr!("tailnet.no_folder").into_owned())
		.map(|root| root.join(id.to_string()))
		.and_then(|dir| {
			create(&dir).map_err(|error| error.to_string())?;
			let changed = {
				let wake = wake.clone();
				move || changed(&wake)
			};
			Tailnet::open(&config(dir), changed).map_err(|error| error.to_string())
		});
	let node = match opened {
		Ok(node) => node,
		Err(error) => {
			tracing::warn!(%error, "cannot open the tailnet's node");
			let failed = Status { error: Some(error), ..Status::default() };
			let gone = {
				let mut nodes = NODES.lock();
				nodes
					.entries
					.iter_mut()
					.find(|entry| entry.id == id)
					.is_some_and(|entry| {
						entry.pending = Arc::new(failed);
						entry.opening = false;
						entry.gone
					})
			};
			if gone {
				release(id, None);
			}
			changed(wake);
			return;
		},
	};
	let abandoned = {
		let mut nodes = NODES.lock();
		match nodes.entries.iter_mut().find(|entry| entry.id == id) {
			Some(entry) if !entry.gone => {
				let overlay: Arc<dyn Overlay> = node.clone();
				overlay::add(Arc::clone(&overlay));
				entry.overlay = Some(overlay);
				entry.node = Some(Arc::clone(&node));
				entry.opening = false;
				false
			},
			_ => true,
		}
	};
	if abandoned {
		if let Err(error) = node.sign_out() {
			tracing::debug!(%error, "cannot sign the abandoned node out");
		}
		release(id, Some(node));
	}
	changed(wake);
}

/// Closes `node` (at once, whoever else holds it), deletes account `id`'s
/// folder and forgets the account.
fn release(id: u32, node: Option<Arc<Tailnet>>) {
	if let Some(node) = node {
		node.close();
	}
	if let Some(root) = root() {
		delete(&root.join(id.to_string()));
	}
	NODES.lock().entries.retain(|entry| entry.id != id);
}

/// What account `id`'s node is opened with: the device is called what its
/// user calls it.
fn config(dir: PathBuf) -> Config {
	let (name, os_version) = device();
	Config {
		dir,
		name: name.clone(),
		app: APP.to_owned(),
		device: name,
		os_version,
		control: std::env::var(CONTROL_ENV)
			.ok()
			.filter(|url| !url.trim().is_empty()),
	}
}

/// The device's name as its user knows it, and its system's version.
#[cfg(target_os = "android")]
fn device() -> (String, String) {
	use stencil_platform::android::device;
	let name = device::name().unwrap_or_else(crate::daemon::identity::hostname);
	let version = device::release().unwrap_or_default();
	(name, version)
}

/// The device's name as its user knows it, and its system's version.
#[cfg(not(target_os = "android"))]
fn device() -> (String, String) {
	(crate::daemon::identity::hostname(), std::env::consts::OS.to_owned())
}

/// Where the nodes keep their folders.
fn root() -> Option<PathBuf> {
	if cfg!(target_os = "android") {
		// `HOME` is the app's `files` folder; `no_backup` is its sibling.
		let home = std::env::var_os("HOME")?;
		Path::new(&home)
			.parent()
			.map(|data| data.join("no_backup").join("tailnet"))
	} else {
		crate::daemon::state_dir().map(|dir| dir.join("tailnet"))
	}
}

/// The numbers of the folders in `root`.
fn numbered(root: &Path) -> Vec<u32> {
	let Ok(entries) = fs::read_dir(root) else {
		return Vec::new();
	};
	let mut ids: Vec<u32> = entries
		.filter_map(Result::ok)
		.filter_map(|entry| entry.file_name().to_str()?.parse().ok())
		.collect();
	ids.sort_unstable();
	ids
}

/// Creates a node's folder, readable by its user alone.
fn create(dir: &Path) -> io::Result<()> {
	let mut builder = fs::DirBuilder::new();
	builder.recursive(true);
	#[cfg(unix)]
	std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
	builder.create(dir)
}

/// Deletes a node's folder.
fn delete(dir: &Path) {
	match fs::remove_dir_all(dir) {
		Ok(()) => {},
		Err(error) if error.kind() == io::ErrorKind::NotFound => {},
		Err(error) => tracing::warn!(%error, "cannot delete the tailnet's folder"),
	}
}

/// Writes account `id`'s [`SIGNED_IN`] file, on a worker thread.
fn mark(id: u32) {
	let spawned = Builder::new("tern-tailnet-mark", Qos::Background).spawn(move || {
		let Some(dir) = root().map(|root| root.join(id.to_string())) else {
			return;
		};
		// Under the lock, so that a sign-out between the look and the write
		// cannot be undone by it.
		let nodes = NODES.lock();
		if !nodes
			.entries
			.iter()
			.any(|entry| entry.id == id && !entry.gone)
		{
			return;
		}
		if let Err(error) = fs::write(dir.join(SIGNED_IN), b"") {
			tracing::warn!(%error, "cannot remember the sign-in");
		}
		drop(nodes);
	});
	if let Err(error) = spawned {
		tracing::warn!(%error, "cannot remember the sign-in");
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A node of operating system `os`.
	fn peer(name: &str, os: &str, online: bool) -> Node {
		Node {
			name: name.to_owned(),
			dns: format!("{name}.example.ts.net"),
			ip: Some([100, 64, 0, 1].into()),
			os: os.to_owned(),
			online,
			login: String::from("me@example.com"),
			tags: Vec::new(),
			ips: vec![[100, 64, 0, 1].into()],
			ssh: Vec::new(),
			id: name.to_owned(),
		}
	}

	#[test]
	fn machines_are_computers_online_first_then_by_name() {
		let status = Status {
			state: State::Running,
			peers: vec![
				peer("zed", "linux", true),
				peer("phone", "iOS", true),
				peer("Atlas", "macOS", false),
				peer("beta", "windows", true),
				peer("tv", "tvOS", true),
				peer("alpha", "linux", true),
			],
			..Status::default()
		};
		let accounts = [Account { id: 3, status: Arc::new(status) }];
		let names: Vec<_> = machines(&accounts)
			.into_iter()
			.map(|machine| machine.node.name)
			.collect();
		assert_eq!(names, ["alpha", "beta", "zed", "Atlas"]);
	}

	#[test]
	fn machines_of_an_account_that_is_not_running_are_not_offered() {
		let status = Status {
			state: State::Approval,
			peers: vec![peer("alpha", "linux", true)],
			..Status::default()
		};
		assert!(machines(&[Account { id: 1, status: Arc::new(status) }]).is_empty());
	}

	#[test]
	fn a_connection_waits_only_for_nodes_that_may_still_have_its_address() {
		let running = Some(Arc::new(Status {
			state: State::Running,
			peers: vec![peer("spark", "linux", true)],
			..Status::default()
		}));
		let failing = Some(Arc::new(Status {
			state: State::Starting,
			error: Some(String::from("no control server")),
			..Status::default()
		}));
		let starting = Some(Arc::new(Status::default()));
		let spark: IpAddr = [100, 64, 0, 1].into();
		let elsewhere: IpAddr = [100, 64, 0, 9].into();

		assert!(!waits(&[running.clone(), failing.clone()], spark), "a running node has it");
		assert!(!waits(&[failing, running.clone()], elsewhere), "the other one failed");
		assert!(!waits(&[starting.clone(), running.clone()], spark), "no need to wait for it");
		assert!(waits(&[starting, running], elsewhere), "one that starts may have it");
		assert!(waits(&[None], spark), "a node being opened may have it");
		assert!(!waits(&[], spark));
	}

	#[test]
	fn folder_numbers_are_read_in_order_and_other_names_skipped() {
		let dir = tempfile::tempdir().expect("a temporary folder");
		for name in ["10", "2", "notes", "7"] {
			fs::create_dir(dir.path().join(name)).expect("a folder");
		}
		assert_eq!(numbered(dir.path()), [2, 7, 10]);
	}
}
