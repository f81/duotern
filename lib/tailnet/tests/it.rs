//! The embedded node against the real library and a test network.
//!
//! Each test starts the test network (`go run ./cmd/testnet` in `go/`: a
//! fake control server, a DERP and STUN server and one peer, all in one
//! process) and opens nodes of its own against it. `STENCIL_TAILNET_LIB`
//! names the library: `just tailnet-test` builds it and runs these.

use std::{
	io::{BufRead, BufReader, Read, Write},
	net::{IpAddr, SocketAddr, TcpStream, UdpSocket},
	path::Path,
	process::{Child, ChildStdin, ChildStdout, Command, Stdio},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	thread::JoinHandle,
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use serde::Deserialize;
use stencil_net::overlay::{Deliver, Overlay, Reach};
use stencil_tailnet::{Ask, Config, Error, SshLogin, State, Status, Tailnet};
use stencil_thread::{Builder, Qos};
use tempfile::TempDir;

/// How long anything may take: the first `go run` compiles the test network.
const TIMEOUT: Duration = Duration::from_secs(90);

/// The password the test network's SSH server wants.
const PASSWORD: &str = "hunter2";

/// The peer of the test network.
#[derive(Deserialize)]
struct Peer {
	/// Its short name.
	name: String,
	/// Its IPv4 tailnet address.
	ip:   IpAddr,
	/// Its IPv6 tailnet address.
	ip6:  IpAddr,
}

/// The line the test network prints once it is ready.
#[derive(Deserialize)]
struct Ready {
	/// The control server's URL.
	control: String,
	/// The peer it serves.
	peer:    Peer,
}

/// A running test network, stopped on drop.
struct Testnet {
	/// The process.
	child:   Child,
	/// Its standard input, which it runs until closed.
	stdin:   Option<ChildStdin>,
	/// Its standard output, kept open so that nothing it prints later breaks.
	_stdout: BufReader<ChildStdout>,
	/// The control server's URL.
	control: String,
	/// The peer.
	peer:    Peer,
}

impl Testnet {
	/// Starts the test network with `args` and waits until it is ready.
	fn start(args: &[&str]) -> Self {
		let mut child = Command::new("go")
			.args(["run", "./cmd/testnet"])
			.args(args)
			.current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("go"))
			// Cargo's own, older than what Go's C toolchain builds for.
			.env_remove("MACOSX_DEPLOYMENT_TARGET")
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.spawn()
			.expect("go runs the test network");
		let stdin = child.stdin.take();
		let mut stdout = BufReader::new(child.stdout.take().expect("piped"));
		let mut line = String::new();
		stdout
			.read_line(&mut line)
			.expect("the test network's first line");
		let ready: Ready = serde_json::from_str(&line)
			.unwrap_or_else(|error| panic!("the test network said {line:?}: {error}"));
		Self { child, stdin, _stdout: stdout, control: ready.control, peer: ready.peer }
	}

	/// A test network that signs every new node in by itself and serves SSH
	/// to `me` with [`PASSWORD`], running commands in `/bin/sh`.
	fn with_ssh() -> Self {
		Self::start(&["-auto", "-ssh-user", "me", "-ssh-password", PASSWORD, "-ssh-shell", "/bin/sh"])
	}
}

impl Drop for Testnet {
	fn drop(&mut self) {
		drop(self.stdin.take());
		let _ = self.child.wait();
	}
}

/// A node of a test network in a state directory of its own.
struct Device {
	/// The node.
	tailnet: Arc<Tailnet>,
	/// A message for every status change.
	changes: flume::Receiver<()>,
	/// The state directory, removed after the node closed.
	_dir:    TempDir,
}

impl Device {
	/// Opens a node of the network at `control`.
	fn open(control: &str) -> Self {
		assert!(
			stencil_tailnet::available(),
			"STENCIL_TAILNET_LIB names the library: run `just tailnet-test`"
		);
		let dir = tempfile::tempdir().expect("a temporary directory");
		let (changed, changes) = flume::unbounded();
		let config = Config {
			dir:        dir.path().to_owned(),
			name:       "pixel".into(),
			app:        "tailnet-test".into(),
			device:     "A test device".into(),
			os_version: "1".into(),
			control:    Some(control.into()),
		};
		let tailnet = Tailnet::open(&config, move || {
			let _ = changed.send(());
		})
		.expect("the node opens");
		Self { tailnet, changes, _dir: dir }
	}

	/// Waits until the node's status is one `ready` accepts, and returns it.
	fn until(&self, what: &str, ready: impl Fn(&Status) -> bool) -> Arc<Status> {
		let deadline = Instant::now() + TIMEOUT;
		loop {
			let status = self.tailnet.status();
			if ready(&status) {
				return status;
			}
			let left = deadline.saturating_duration_since(Instant::now());
			assert!(!left.is_zero(), "timed out waiting for {what}; the status is {status:?}");
			let _ = self.changes.recv_timeout(left);
		}
	}

	/// Waits until the node runs and sees the network's peer.
	fn running(&self, peer: &Peer) -> Arc<Status> {
		self.until("the node to run and see its peer", |status| {
			status.state == State::Running && status.peers.iter().any(|p| p.name == peer.name)
		})
	}

	/// A login to the peer's SSH server as `me`, answering its questions
	/// with `answer`.
	fn ssh(
		&self,
		peer: &Peer,
		answer: impl Fn(Ask) -> Option<String> + Send + Sync + 'static,
	) -> stencil_tailnet::Ssh {
		let login = SshLogin {
			host:      peer.ip,
			port:      22,
			user:      "me".into(),
			key:       None,
			host_keys: Vec::new(),
			timeout:   Duration::from_secs(30),
		};
		self
			.tailnet
			.ssh(login, answer)
			.expect("the login is prepared")
	}
}

/// Opens `url` as a browser would: the test network completes the sign-in
/// that asked for it.
fn browse(url: &str) {
	let rest = url
		.strip_prefix("http://")
		.unwrap_or_else(|| panic!("the test network's links are plain http: {url}"));
	let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
	let mut stream = TcpStream::connect(host).expect("the link's server answers");
	write!(stream, "GET /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
		.expect("the request goes out");
	let mut answer = String::new();
	stream
		.read_to_string(&mut answer)
		.expect("the page comes back");
	assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

/// Sends back every datagram `socket` receives, until `stop`.
fn echo(socket: UdpSocket, stop: Arc<AtomicBool>) -> JoinHandle<()> {
	socket
		.set_read_timeout(Some(Duration::from_millis(50)))
		.expect("a read timeout");
	Builder::new("tailnet-test-echo", Qos::User)
		.spawn(move || {
			let mut buffer = [0; 1500];
			while !stop.load(Ordering::Relaxed) {
				if let Ok((len, from)) = socket.recv_from(&mut buffer) {
					let _ = socket.send_to(&buffer[..len], from);
				}
			}
		})
		.expect("the echo thread starts")
}

#[test]
#[ignore = "needs the Go library: just tailnet-test"]
fn signs_in_through_a_link_and_sees_the_peer() {
	let net = Testnet::start(&[]);
	let device = Device::open(&net.control);

	let waiting = device.until("a sign-in link", |s| s.state == State::SignIn && s.url.is_some());
	browse(waiting.url.as_deref().expect("the link"));

	let status = device.running(&net.peer);
	let peer = status
		.peers
		.iter()
		.find(|p| p.name == net.peer.name)
		.unwrap();
	assert!(peer.ips.contains(&net.peer.ip) && peer.ips.contains(&net.peer.ip6), "{peer:?}");
	assert!(peer.online);
	assert_eq!(status.name, "pixel");
	assert!(!status.addrs.is_empty() && !status.tailnet.is_empty() && !status.login.is_empty());
	assert_eq!(status.url, None, "the link is spent once signed in");
	assert_eq!(device.tailnet.reaches(net.peer.ip), Reach::Yes);
	assert_eq!(device.tailnet.reaches("192.0.2.1".parse().unwrap()), Reach::No);
}

#[test]
#[ignore = "needs the Go library: just tailnet-test"]
fn datagrams_go_through_the_overlay() {
	let echoing = UdpSocket::bind("127.0.0.1:0").expect("a local port");
	let port = echoing.local_addr().unwrap().port();
	let net = Testnet::start(&["-auto", "-udp", &format!("8376=127.0.0.1:{port}")]);
	let stop = Arc::new(AtomicBool::new(false));
	let echo = echo(echoing, Arc::clone(&stop));
	let device = Device::open(&net.control);
	device.running(&net.peer);

	let (delivered, received) = flume::unbounded();
	let deliver: Deliver = Arc::new(move |from: SocketAddr, data: &[u8]| {
		let _ = delivered.send((from, data.to_vec()));
	});
	for ip in [net.peer.ip, net.peer.ip6] {
		let socket = device
			.tailnet
			.socket(ip, Arc::clone(&deliver))
			.expect("a socket");
		let to = SocketAddr::new(ip, 8376);
		let deadline = Instant::now() + TIMEOUT;
		// The first datagrams may wait for the path to the peer.
		// Earlier retries may still be answered, from the other family too.
		let data = loop {
			let _ = socket.send(to, b"ping");
			if let Ok((from, data)) = received.recv_timeout(Duration::from_millis(500))
				&& from == to
			{
				break data;
			}
			assert!(Instant::now() < deadline, "no reply from the peer at {ip}");
		};
		assert_eq!(data, b"ping");
	}

	stop.store(true, Ordering::Relaxed);
	echo.join().unwrap();
}

#[test]
#[ignore = "needs the Go library: just tailnet-test"]
fn logs_in_over_ssh_and_runs_commands() {
	let net = Testnet::with_ssh();
	let device = Device::open(&net.control);
	device.running(&net.peer);

	// A wrong password is asked for again, and giving up is a refusal.
	let asked = Arc::new(Mutex::new(Vec::new()));
	let tries = Arc::new(AtomicBool::new(false));
	let ssh = device.ssh(&net.peer, {
		let asked = Arc::clone(&asked);
		move |ask| {
			asked.lock().push(ask.clone());
			match ask {
				Ask::Password { .. } if !tries.swap(true, Ordering::Relaxed) => Some("nope".into()),
				Ask::Password { .. } => Some(PASSWORD.into()),
				_ => None,
			}
		}
	});
	ssh.login().expect("the second password is taken");
	let asked = asked.lock();
	let user = "me".to_owned();
	assert_eq!(asked.first(), Some(&Ask::Password { user: user.clone(), retry: false }));
	assert_eq!(asked.last(), Some(&Ask::Password { user, retry: true }));

	let mut running = ssh
		.run("cat; echo oops >&2; exit 7", true)
		.expect("the command starts");
	let mut stdin = running.stdin.take().expect("it has an input");
	stdin.write_all(b"hello\n").unwrap();
	drop(stdin);
	let (mut out, mut err) = (String::new(), String::new());
	running.stdout.read_to_string(&mut out).unwrap();
	running.stderr.read_to_string(&mut err).unwrap();
	assert_eq!((out.as_str(), err.as_str()), ("hello\n", "oops\n"));
	assert_eq!(running.wait().unwrap(), 7);

	let mut running = ssh.run("echo fine", false).expect("the command starts");
	assert!(running.stdin.is_none());
	let mut out = String::new();
	running.stdout.read_to_string(&mut out).unwrap();
	assert_eq!(out, "fine\n");
	assert_eq!(running.wait().unwrap(), 0);

	let refused = device.ssh(&net.peer, |_| None);
	assert!(matches!(refused.login(), Err(Error::Denied(_))));
}

#[test]
#[ignore = "needs the Go library: just tailnet-test"]
fn closing_ends_a_login_that_waits_for_an_answer() {
	let net = Testnet::with_ssh();
	let device = Device::open(&net.control);
	device.running(&net.peer);

	let (asked, question) = flume::bounded(1);
	let (release, released) = flume::bounded::<()>(1);
	let ssh = Arc::new(device.ssh(&net.peer, move |ask| {
		let _ = asked.send(ask);
		// The user never answers: the closure waits until its owner lets go.
		let _ = released.recv();
		None
	}));
	let (ended, login) = flume::bounded(1);
	let waiting = Builder::new("tailnet-test-login", Qos::User)
		.spawn({
			let ssh = Arc::clone(&ssh);
			move || {
				let _ = ended.send(ssh.login());
			}
		})
		.expect("the login thread starts");
	assert!(matches!(question.recv_timeout(TIMEOUT), Ok(Ask::Password { .. })));
	assert!(login.try_recv().is_err(), "the login waits for the answer");

	ssh.close();
	let result = login.recv_timeout(TIMEOUT).expect("closing ends the login");
	assert!(matches!(result, Err(Error::Closed)), "{result:?}");

	drop(release);
	waiting.join().unwrap();
}
