package main

import (
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"sync"
	"testing"
	"time"

	"tailscale.com/ipn/ipnstate"

	"stencil.so/tailnet/cmd/testnet/network"
)

// patience is how long a test waits for something the network does.
const patience = 8 * time.Second

// startNetwork runs a test network that stops with t.
func startNetwork(t *testing.T, options network.Options) *network.Network {
	t.Helper()
	tailnet, err := network.Start(options)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(tailnet.Close)
	return tailnet
}

// startPeer joins a tsnet node called name to the network, ready at once.
func startPeer(t *testing.T, tailnet *network.Network, name string) {
	t.Helper()
	if _, err := tailnet.Join(name, t.TempDir()); err != nil {
		t.Fatal(err)
	}
}

// kindOf is the kind of a library error, or a description when err has none.
func kindOf(err error) string {
	var kind *kindError
	if errors.As(err, &kind) {
		return kind.kind
	}
	return fmt.Sprintf("no kind (%v)", err)
}

// reported is one status a node reports.
type reported struct {
	Status ipnstate.Status `json:"status"`
	Error  string          `json:"error"`
}

// String describes the status in a failure message.
func (s reported) String() string {
	return fmt.Sprintf("state %q, URL %q, %d peers, error %q", s.Status.BackendState, s.Status.AuthURL, len(s.Status.Peer), s.Error)
}

// isUp reports whether the node is up with an address.
func isUp(s reported) bool {
	return s.Status.BackendState == "Running" && len(s.Status.TailscaleIPs) > 0
}

// hasPeer reports whether the node lists a peer called name.
func hasPeer(s reported, name string) bool {
	for _, peer := range s.Status.Peer {
		if peer.HostName == name {
			return true
		}
	}
	return false
}

// watcher records every status a node reports.
type watcher struct {
	mu      sync.Mutex
	history []reported
	err     error
	changed chan struct{}
}

// newWatcher makes a watcher that has seen nothing.
func newWatcher() *watcher {
	return &watcher{changed: make(chan struct{})}
}

// report is the status callback of a node.
func (w *watcher) report(text string) {
	var s reported
	err := json.Unmarshal([]byte(text), &s)
	w.mu.Lock()
	defer w.mu.Unlock()
	if err != nil {
		w.err = fmt.Errorf("status %q: %w", text, err)
	} else {
		w.history = append(w.history, s)
	}
	close(w.changed)
	w.changed = make(chan struct{})
}

// await returns the latest status once ok accepts it, and fails the test when
// that does not happen in time.
func (w *watcher) await(t *testing.T, what string, ok func(reported) bool) reported {
	t.Helper()
	deadline := time.After(patience)
	for {
		w.mu.Lock()
		err, changed := w.err, w.changed
		var last reported
		seen := len(w.history) > 0
		if seen {
			last = w.history[len(w.history)-1]
		}
		w.mu.Unlock()
		if err != nil {
			t.Fatal(err)
		}
		if seen && ok(last) {
			return last
		}
		select {
		case <-changed:
		case <-deadline:
			t.Fatalf("timed out waiting for %s; the last status was: %s", what, last)
		}
	}
}

// saw reports whether any status so far satisfied ok.
func (w *watcher) saw(ok func(reported) bool) bool {
	w.mu.Lock()
	defer w.mu.Unlock()
	for _, s := range w.history {
		if ok(s) {
			return true
		}
	}
	return false
}

// testNode is a node of the library under test and what it reported.
type testNode struct {
	*node
	watch *watcher
	stop  func()
}

// openTestNode opens a node that keeps its login in dir, closed when t ends.
func openTestNode(t *testing.T, tailnet *network.Network, dir, hostname string) *testNode {
	t.Helper()
	w := newWatcher()
	n, err := openNode(config{
		Dir:       dir,
		Hostname:  hostname,
		App:       "test",
		Device:    "Test device",
		OSVersion: "1",
		Control:   tailnet.URL(),
	}, w.report)
	if err != nil {
		t.Fatal(err)
	}
	tn := &testNode{node: n, watch: w, stop: sync.OnceFunc(n.close)}
	t.Cleanup(tn.stop)
	return tn
}

// signIn opens the node's sign-in URL as a browser does and waits until it runs.
func (n *testNode) signIn(t *testing.T) reported {
	t.Helper()
	s := n.watch.await(t, "a sign-in URL", func(s reported) bool { return s.Status.AuthURL != "" })
	get(t, s.Status.AuthURL, http.StatusOK)
	return n.watch.await(t, "the node running", isUp)
}

// get fetches url and fails the test unless it answers with status.
func get(t *testing.T, url string, status int) {
	t.Helper()
	client := http.Client{Timeout: patience}
	resp, err := client.Get(url)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != status {
		t.Fatalf("GET %s: status %d, want %d", url, resp.StatusCode, status)
	}
}
