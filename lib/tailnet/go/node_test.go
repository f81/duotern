package main

import (
	"net/http"
	"strings"
	"testing"

	"stencil.so/tailnet/cmd/testnet/network"
)

// A new node reports where to sign in, and once that login completes it runs
// and lists the tailnet's other computers.
func TestNodeSignsIn(t *testing.T) {
	tailnet := startNetwork(t, network.Options{})
	startPeer(t, tailnet, "spark")
	n := openTestNode(t, tailnet, t.TempDir(), "phone")

	url := n.watch.await(t, "a sign-in URL", func(s reported) bool { return s.Status.AuthURL != "" }).Status.AuthURL
	if !strings.HasPrefix(url, tailnet.URL()+"/auth/") {
		t.Fatalf("sign-in URL %q is not on the control server %q", url, tailnet.URL())
	}
	if n.watch.saw(isUp) {
		t.Fatal("the node ran before its login completed")
	}
	get(t, url, http.StatusOK)

	s := n.watch.await(t, "the node running with its peer", func(s reported) bool { return isUp(s) && hasPeer(s, "spark") })
	if s.Error != "" {
		t.Fatalf("running with the error %q", s.Error)
	}
}

// A login saved in the node's directory brings it back without a sign-in URL.
func TestNodeRemembersLogin(t *testing.T) {
	tailnet := startNetwork(t, network.Options{})
	startPeer(t, tailnet, "spark")
	dir := t.TempDir()

	first := openTestNode(t, tailnet, dir, "phone")
	first.signIn(t)
	first.stop()

	second := openTestNode(t, tailnet, dir, "phone")
	second.watch.await(t, "the node running with its peer", func(s reported) bool { return isUp(s) && hasPeer(s, "spark") })
	if second.watch.saw(func(s reported) bool { return s.Status.AuthURL != "" }) {
		t.Fatal("a saved login asked to sign in again")
	}
}

// Signing out leaves the node waiting for a login.
func TestNodeSignsOut(t *testing.T) {
	tailnet := startNetwork(t, network.Options{})
	n := openTestNode(t, tailnet, t.TempDir(), "phone")
	n.signIn(t)

	if err := n.logout(); err != nil {
		t.Fatal(err)
	}
	n.watch.await(t, "the node needing a login", func(s reported) bool { return s.Status.BackendState == "NeedsLogin" })
}

// A tailnet that approves devices keeps a signed-in node waiting until an
// admin approves it.
func TestNodeWaitsForApproval(t *testing.T) {
	tailnet := startNetwork(t, network.Options{Approve: true})
	n := openTestNode(t, tailnet, t.TempDir(), "phone")

	url := n.watch.await(t, "a sign-in URL", func(s reported) bool { return s.Status.AuthURL != "" }).Status.AuthURL
	get(t, url, http.StatusOK)
	n.watch.await(t, "the node waiting for approval", func(s reported) bool { return s.Status.BackendState == "NeedsMachineAuth" })
	if n.watch.saw(isUp) {
		t.Fatal("the node ran before it was approved")
	}

	resp, err := http.Post(tailnet.URL()+"/approve", "text/plain", nil)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("POST /approve: status %d", resp.StatusCode)
	}
	n.watch.await(t, "the node running", isUp)
}
