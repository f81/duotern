package main

import (
	"context"
	"encoding/json"
	"fmt"
	"net"
	"net/netip"
	"slices"
	"strings"
	"sync"
	"time"

	"tailscale.com/client/local"
	"tailscale.com/envknob"
	"tailscale.com/hostinfo"
	"tailscale.com/ipn"
	"tailscale.com/ipn/ipnstate"
	"tailscale.com/tsnet"
)

// statusInterval is the shortest time between two status snapshots: five a
// second at most.
const statusInterval = 200 * time.Millisecond

// watchMask is what the node's change feed is asked for: the state, and the
// peers coming, going and changing, patches (online, last seen, home relay)
// included. What changed is not read from the feed: any message means the
// status is to be read again.
const watchMask = ipn.NotifyInitialState | ipn.NotifyPeerChanges | ipn.NotifyPeerPatches

// startingStatus is the status of a node that is not up yet, in the shape
// `tailscale status --json` prints one: it says what a node says until its
// backend exists.
const startingStatus = `{"BackendState":"NoState","AuthURL":"","TailscaleIPs":[],"Peer":{},"User":{},"Health":[]}`

// config is what a node is opened with.
type config struct {
	// Dir is the node's state directory: its keys and its login.
	Dir string `json:"dir"`
	// Hostname is what the node is called in the tailnet.
	Hostname string `json:"hostname"`
	// App names the program, as the control server shows it.
	App string `json:"app"`
	// Device is the device's model, as the control server shows it.
	Device string `json:"device"`
	// OSVersion is the device's system version, as the control server shows it.
	OSVersion string `json:"os_version"`
	// Control is the control server's URL; empty means Tailscale's own.
	Control string `json:"control"`
}

// snapshot is one status as the C interface hands it out.
type snapshot struct {
	// Status is the node's status as `tailscale status --json` prints it.
	Status json.RawMessage `json:"status"`
	// Error is the node's last error, or empty.
	Error string `json:"error"`
}

// node is one embedded tsnet server: a device of one tailnet, with its state
// directory, its sockets and its SSH connections.
type node struct {
	// cfg is what the node was opened with.
	cfg config
	// srv is the tsnet server. Only the backend start touches it before
	// `ready` is closed.
	srv *tsnet.Server
	// status receives the snapshots, one at a time.
	status func(string)

	// ctx ends when the node is closed.
	ctx    context.Context
	cancel context.CancelFunc
	// ready is closed once the backend start returned, successfully or not.
	ready chan struct{}
	// startErr and lc are written before ready is closed and only read after.
	startErr error
	lc       *local.Client
	// wake asks the publisher for a new snapshot; one pending ask is enough.
	wake chan struct{}
	// routines counts the goroutines the node runs.
	routines sync.WaitGroup

	// mu guards what follows, and is held while the network is poked, so that
	// closing waits for that.
	mu      sync.Mutex
	closed  bool
	lastErr string
	socks   map[*udpSocket]struct{}
	conns   map[*sshConn]struct{}
}

// quietLogs makes sure, once for the process, that nothing is ever uploaded to
// Tailscale's log service.
var quietLogs sync.Once

// live is every node of the process that is not closed, for the link change.
var live struct {
	mu    sync.Mutex
	nodes map[*node]struct{}
}

// openNode starts a node in the background and returns at once. Without a
// login saved in its directory the backend begins one by itself while it
// starts, so no login is begun here. `status` is called once at the start,
// then after every change, and never after the node's `close` returned.
func openNode(cfg config, status func(json string)) (*node, error) {
	if cfg.Dir == "" {
		return nil, newKindError(kindFailed, "a node needs a state directory")
	}
	if status == nil {
		return nil, newKindError(kindFailed, "a node needs a status callback")
	}
	quietLogs.Do(envknob.SetNoLogsNoSupport)
	if cfg.App != "" {
		hostinfo.SetApp(cfg.App)
	}
	if cfg.Device != "" {
		hostinfo.SetDeviceModel(cfg.Device)
	}
	if cfg.OSVersion != "" {
		hostinfo.SetOSVersion(cfg.OSVersion)
	}

	ctx, cancel := context.WithCancel(context.Background())
	n := &node{
		cfg: cfg,
		srv: &tsnet.Server{
			Dir:        cfg.Dir,
			Hostname:   cfg.Hostname,
			ControlURL: cfg.Control,
			UserLogf:   userLogf,
			Logf:       backendLogf,
		},
		status: status,
		ctx:    ctx,
		cancel: cancel,
		ready:  make(chan struct{}),
		wake:   make(chan struct{}, 1),
		socks:  make(map[*udpSocket]struct{}),
		conns:  make(map[*sshConn]struct{}),
	}

	live.mu.Lock()
	if live.nodes == nil {
		live.nodes = make(map[*node]struct{})
	}
	live.nodes[n] = struct{}{}
	live.mu.Unlock()

	n.routines.Add(2)
	go n.start()
	go n.publish()
	return n, nil
}

// start brings the backend up, then the feed of its changes. The backend
// begins an interactive login itself when none is saved.
func (n *node) start() {
	defer n.routines.Done()
	defer recoverLog("node start")
	// Closing the node waits for this, whatever happens below.
	defer n.poke()
	defer close(n.ready)
	err := n.begin()
	n.startErr = err
	if err == nil {
		n.routines.Add(1)
		go n.watch()
		return
	}
	logf(levelError, "the node did not start: %v", err)
	n.setError(fmt.Sprintf("the node did not start: %v", err))
}

// begin starts the tsnet server and fetches the client of its local API. A
// panic in there is an error of the start.
func (n *node) begin() (err error) {
	defer func() {
		if found := recover(); found != nil {
			err = fmt.Errorf("panic: %v", found)
		}
	}()
	if err := n.srv.Start(); err != nil {
		return err
	}
	n.lc, err = n.srv.LocalClient()
	return err
}

// pages is the site the tailnet's sign-in and confirmation pages are on,
// without a slash at its end: the control server's own, which for Tailscale's
// is not the one its nodes talk to.
func (n *node) pages() string {
	if n.cfg.Control == "" || ipn.IsLoginServerSynonym(n.cfg.Control) {
		return "https://login.tailscale.com"
	}
	return strings.TrimRight(n.cfg.Control, "/")
}

// started reports whether the backend is up and its local API usable.
func (n *node) started() bool {
	select {
	case <-n.ready:
		return n.startErr == nil && n.lc != nil
	default:
		return false
	}
}

// poke asks the publisher for a new snapshot.
func (n *node) poke() {
	select {
	case n.wake <- struct{}{}:
	default:
	}
}

// setError remembers the node's last error, or forgets it when empty.
func (n *node) setError(message string) {
	n.mu.Lock()
	n.lastErr = message
	n.mu.Unlock()
}

// watch follows the backend's change feed and wakes the publisher for every
// message. The feed is opened again when it ends, for it is closed on a
// watcher that falls behind.
func (n *node) watch() {
	defer n.routines.Done()
	defer recoverLog("node watch")
	for n.ctx.Err() == nil {
		watcher, err := n.lc.WatchIPNBus(n.ctx, watchMask)
		if err == nil {
			for err == nil {
				var change ipn.Notify
				change, err = watcher.Next()
				if err != nil {
					break
				}
				if change.ErrMessage != nil {
					n.setError(*change.ErrMessage)
				}
				if change.LoginFinished != nil || (change.State != nil && *change.State == ipn.Running) {
					n.setError("")
				}
				n.poke()
			}
			watcher.Close()
		}
		if n.ctx.Err() != nil {
			return
		}
		logf(levelWarn, "the node's change feed ended: %v", err)
		n.poke()
		select {
		case <-n.ctx.Done():
			return
		case <-time.After(time.Second):
		}
	}
}

// publish hands out the snapshots: one at once, a first that says what a node
// says before its backend exists, then one for every run of changes, at most
// one in each statusInterval. It is the only caller of the callback, so no two
// run at once.
func (n *node) publish() {
	defer n.routines.Done()
	defer recoverLog("node publish")
	if first, ok := n.encode(json.RawMessage(startingStatus)); ok {
		n.emit(first)
	}
	last := time.Now()
	for {
		select {
		case <-n.ctx.Done():
			return
		case <-n.wake:
		}
		if wait := statusInterval - time.Since(last); wait > 0 {
			select {
			case <-n.ctx.Done():
				return
			case <-time.After(wait):
			}
		}
		// Changes during the read ask for the next snapshot.
		select {
		case <-n.wake:
		default:
		}
		if status, ok := n.read(); ok {
			n.emit(status)
			last = time.Now()
		}
	}
}

// read fetches the node's status and makes a snapshot of it. A node whose
// backend is not up says what the first snapshot says. It reports false when
// the status could not be read; another read is then asked for.
func (n *node) read() (string, bool) {
	status := json.RawMessage(startingStatus)
	if n.started() {
		ctx, cancel := context.WithTimeout(n.ctx, 10*time.Second)
		got, err := n.lc.Status(ctx)
		cancel()
		if err != nil {
			if n.ctx.Err() == nil {
				logf(levelWarn, "reading the node's status failed: %v", err)
				time.AfterFunc(time.Second, n.poke)
			}
			return "", false
		}
		if status, err = json.Marshal(got); err != nil {
			logf(levelError, "encoding the node's status failed: %v", err)
			return "", false
		}
	}
	return n.encode(status)
}

// encode makes a snapshot of `status`: the JSON the C interface hands out,
// with the node's last error beside it.
func (n *node) encode(status json.RawMessage) (string, bool) {
	n.mu.Lock()
	message := n.lastErr
	n.mu.Unlock()
	out, err := json.Marshal(snapshot{Status: status, Error: message})
	if err != nil {
		logf(levelError, "encoding the node's snapshot failed: %v", err)
		return "", false
	}
	return string(out), true
}

// emit gives one snapshot to the callback, unless the node is closing.
func (n *node) emit(text string) {
	if n.ctx.Err() != nil {
		return
	}
	n.status(text)
}

// await waits, when `wait`, until the backend start returned, then reports
// whether the node can be used: closed, or not started, are failures.
func (n *node) await(wait bool) error {
	if wait {
		select {
		case <-n.ready:
		case <-n.ctx.Done():
			return closedError("the node")
		}
	} else {
		select {
		case <-n.ready:
		default:
			return newKindError(kindNotRunning, "the node is still starting")
		}
	}
	if n.ctx.Err() != nil {
		return closedError("the node")
	}
	if n.startErr != nil || n.lc == nil {
		return newKindError(kindNotRunning, "the node did not start: %v", n.startErr)
	}
	return nil
}

// current reads the node's status without its peers.
func (n *node) current(wait bool) (*ipnstate.Status, error) {
	if err := n.await(wait); err != nil {
		return nil, err
	}
	ctx, cancel := context.WithTimeout(n.ctx, 10*time.Second)
	defer cancel()
	status, err := n.lc.StatusWithoutPeers(ctx)
	if err != nil {
		return nil, n.failure("reading the node's status", err)
	}
	return status, nil
}

// failure turns an error of a call on the local API into the C interface's:
// closed when the node was closed meanwhile, unreachable when the call ran out
// of time, failed else.
func (n *node) failure(what string, err error) error {
	switch {
	case n.ctx.Err() != nil:
		return closedError("the node")
	case isTimeout(err):
		return newKindError(kindUnreachable, "%s timed out", what)
	default:
		return newKindError(kindFailed, "%s failed: %v", what, err)
	}
}

// dialPeer opens a TCP connection to `target`, which must be an address of a
// current peer of the node's tailnet, through the node's own network stack and
// nothing else: tsnet's own Dial falls back to the device's network for an
// address that is no peer's, and what is sent there is not the tailnet's. A
// node that is still starting is waited for until `ctx` ends; an address that
// no peer has fails as unreachable before anything is sent.
func (n *node) dialPeer(ctx context.Context, target netip.AddrPort) (net.Conn, error) {
	if err := n.await(true); err != nil {
		return nil, err
	}
	for {
		status, err := n.lc.Status(ctx)
		if err != nil {
			if ctx.Err() != nil {
				return nil, ctx.Err()
			}
			return nil, n.failure("reading the node's status", err)
		}
		switch status.BackendState {
		case ipn.Running.String():
			return n.dialStack(ctx, status, target)
		case ipn.Starting.String():
			select {
			case <-ctx.Done():
				return nil, ctx.Err()
			case <-time.After(100 * time.Millisecond):
			}
		default:
			return nil, newKindError(kindNotRunning, "the node is not running (it is %s)", status.BackendState)
		}
	}
}

// dialStack dials `target` through the node's network stack, when one of the
// peers in `status` has that address.
func (n *node) dialStack(ctx context.Context, status *ipnstate.Status, target netip.AddrPort) (net.Conn, error) {
	address := target.Addr().Unmap()
	known := false
	for _, peer := range status.Peer {
		if slices.Contains(peer.TailscaleIPs, address) {
			known = true
			break
		}
	}
	if !known || target.Port() == 0 {
		return nil, newKindError(kindUnreachable, "%s is not a computer of the tailnet", target)
	}
	dialer, ok := n.srv.Sys().Dialer.GetOK()
	if !ok || dialer.NetstackDialTCP == nil {
		return nil, newKindError(kindFailed, "the node has no network stack to dial through")
	}
	return dialer.NetstackDialTCP(ctx, netip.AddrPortFrom(address, target.Port()))
}

// login begins a new interactive login: for an expired key, or a login that
// was given up. The sign-in URL arrives with the next snapshot; one that is
// still good is handed out again.
func (n *node) login() error {
	if err := n.await(true); err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(n.ctx, 10*time.Second)
	defer cancel()
	if err := n.lc.StartLoginInteractive(ctx); err != nil {
		return n.failure("beginning the sign-in", err)
	}
	n.poke()
	return nil
}

// logout signs the node out at the control server, waiting at most five
// seconds, and leaves it needing a login.
func (n *node) logout() error {
	if err := n.await(true); err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(n.ctx, 5*time.Second)
	defer cancel()
	if err := n.lc.Logout(ctx); err != nil {
		return n.failure("signing out", err)
	}
	n.poke()
	return nil
}

// close ends the node: its sockets and SSH connections first, then the
// backend. No snapshot is handed out once it returned. It must not be called
// from the status callback, and an SSH question must have been answered.
func (n *node) close() {
	n.mu.Lock()
	if n.closed {
		n.mu.Unlock()
		return
	}
	n.closed = true
	socks := make([]*udpSocket, 0, len(n.socks))
	for s := range n.socks {
		socks = append(socks, s)
	}
	conns := make([]*sshConn, 0, len(n.conns))
	for c := range n.conns {
		conns = append(conns, c)
	}
	n.mu.Unlock()

	live.mu.Lock()
	delete(live.nodes, n)
	live.mu.Unlock()

	n.cancel()
	for _, s := range socks {
		s.close()
	}
	for _, c := range conns {
		c.close()
	}
	// The backend must not be closed while it still starts.
	<-n.ready
	n.routines.Wait()
	n.shutdown()
}

// shutdown closes the tsnet server; a panic in there is only logged.
func (n *node) shutdown() {
	defer recoverLog("node shutdown")
	if err := n.srv.Close(); err != nil {
		logf(levelWarn, "closing the node: %v", err)
	}
}

// addSocket registers a socket of the node, so that closing the node closes it.
func (n *node) addSocket(s *udpSocket) error {
	n.mu.Lock()
	defer n.mu.Unlock()
	if n.closed {
		return closedError("the node")
	}
	n.socks[s] = struct{}{}
	return nil
}

// forgetSocket removes a closed socket from the node.
func (n *node) forgetSocket(s *udpSocket) {
	n.mu.Lock()
	delete(n.socks, s)
	n.mu.Unlock()
}

// addConn registers an SSH connection of the node, so that closing the node
// closes it.
func (n *node) addConn(c *sshConn) error {
	n.mu.Lock()
	defer n.mu.Unlock()
	if n.closed {
		return closedError("the node")
	}
	n.conns[c] = struct{}{}
	return nil
}

// forgetConn removes a closed SSH connection from the node.
func (n *node) forgetConn(c *sshConn) {
	n.mu.Lock()
	delete(n.conns, c)
	n.mu.Unlock()
}

// link coalesces the link changes of the process: one runs at a time, and any
// number that arrive meanwhile are one more.
var link struct {
	mu      sync.Mutex
	running bool
	again   bool
}

// linkChanged tells every node that the device's network may have changed.
// It returns once the nodes were told, or at once when another call is doing
// that and will do it again.
func linkChanged() {
	link.mu.Lock()
	if link.running {
		link.again = true
		link.mu.Unlock()
		return
	}
	link.running = true
	link.mu.Unlock()
	for {
		live.mu.Lock()
		nodes := make([]*node, 0, len(live.nodes))
		for n := range live.nodes {
			nodes = append(nodes, n)
		}
		live.mu.Unlock()
		for _, n := range nodes {
			n.linkChanged()
		}
		link.mu.Lock()
		if !link.again {
			link.running = false
			link.mu.Unlock()
			return
		}
		link.again = false
		link.mu.Unlock()
	}
}

// linkChanged makes the node take stock of the network again. The network
// monitor is told first, as the Android client does, so that it reads the
// interfaces (on a device where nothing announces changes it only learns of
// them this way) and the backend reacts to what it finds. Then the node's
// sockets are rebound and the relay connections, which may have died unnoticed
// while the process was frozen, are dropped and the home relay is connected
// again, so that existing connections recover in about a round trip instead of
// waiting for their pings to fail. Finally the node's addresses are looked up
// again, which lets peers learn the new endpoints.
func (n *node) linkChanged() {
	defer recoverLog("link change")
	n.mu.Lock()
	defer n.mu.Unlock()
	if n.closed || !n.started() {
		return
	}
	sys := n.srv.Sys()
	if monitor, ok := sys.NetMon.GetOK(); ok {
		monitor.InjectEvent()
	}
	if conn, ok := sys.MagicSock.GetOK(); ok {
		conn.SetNetworkUp(false)
		conn.Rebind()
		conn.SetNetworkUp(true)
		conn.ReSTUN("link-changed")
	}
}
