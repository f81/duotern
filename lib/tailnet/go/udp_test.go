package main

import (
	"net/netip"
	"sync/atomic"
	"testing"
	"time"

	"stencil.so/tailnet/cmd/testnet/network"
)

// datagram is one that a socket received.
type datagram struct {
	from netip.AddrPort
	data string
}

// listener is a UDP socket of a test node and what it receives.
type listener struct {
	*udpSocket
	got chan datagram
	// closed is set once the socket's close returned.
	closed atomic.Bool
	// late counts datagrams delivered after that.
	late atomic.Int32
}

// listen opens a UDP socket of the family on n.
func listen(t *testing.T, n *testNode, v6 bool) *listener {
	t.Helper()
	l := &listener{got: make(chan datagram, 64)}
	socket, err := n.openUDP(v6, func(from netip.AddrPort, data []byte) {
		if l.closed.Load() {
			l.late.Add(1)
			return
		}
		select {
		case l.got <- datagram{from: from, data: string(data)}:
		default:
		}
	})
	if err != nil {
		t.Fatal(err)
	}
	l.udpSocket = socket
	return l
}

// same reports whether two addresses are one, whichever way IPv4 is written.
func same(a, b netip.AddrPort) bool {
	return a.Addr().Unmap() == b.Addr().Unmap() && a.Port() == b.Port()
}

// deliver sends payload from one socket to the other until it arrives, and
// checks the sender it arrives from.
func deliver(t *testing.T, from, to *listener, payload string) {
	t.Helper()
	tick := time.NewTicker(100 * time.Millisecond)
	defer tick.Stop()
	deadline := time.After(patience)
	for {
		from.send(to.addr(), []byte(payload))
		select {
		case d := <-to.got:
			if d.data != payload {
				t.Fatalf("received %q, want %q", d.data, payload)
			}
			if !same(d.from, from.addr()) {
				t.Fatalf("received from %v, want %v", d.from, from.addr())
			}
			return
		case <-tick.C:
		case <-deadline:
			t.Fatalf("%q from %v never reached %v", payload, from.addr(), to.addr())
		}
	}
}

// Two nodes exchange datagrams both ways over both address families, each
// seeing the other's address as the sender, and a closed socket receives none.
func TestUDPExchange(t *testing.T) {
	tailnet := startNetwork(t, network.Options{})
	a := openTestNode(t, tailnet, t.TempDir(), "alpha")
	b := openTestNode(t, tailnet, t.TempDir(), "bravo")
	a.signIn(t)
	b.signIn(t)
	a.watch.await(t, "alpha listing bravo", func(s reported) bool { return hasPeer(s, "bravo") })
	b.watch.await(t, "bravo listing alpha", func(s reported) bool { return hasPeer(s, "alpha") })

	for _, family := range []struct {
		name string
		v6   bool
	}{{"v4", false}, {"v6", true}} {
		t.Run(family.name, func(t *testing.T) {
			left := listen(t, a, family.v6)
			right := listen(t, b, family.v6)
			if left.addr().Addr().Unmap().Is6() != family.v6 {
				t.Fatalf("socket address %v is not of the requested family", left.addr())
			}
			deliver(t, left, right, "ping")
			deliver(t, right, left, "pong")

			// Whatever the retries left in flight has arrived or been dropped.
			time.Sleep(300 * time.Millisecond)
			right.close()
			right.closed.Store(true)
			for range 10 {
				left.send(right.addr(), []byte("late"))
				time.Sleep(50 * time.Millisecond)
			}
			if n := right.late.Load(); n != 0 {
				t.Fatalf("%d datagrams arrived after close", n)
			}
		})
	}
}

// A node that is not running has no tailnet address to open a socket on.
func TestUDPNeedsRunningNode(t *testing.T) {
	tailnet := startNetwork(t, network.Options{})
	n := openTestNode(t, tailnet, t.TempDir(), "phone")

	_, err := n.openUDP(false, func(netip.AddrPort, []byte) {})
	if got := kindOf(err); got != "not_running" {
		t.Fatalf("error kind %s, want not_running", got)
	}
}
