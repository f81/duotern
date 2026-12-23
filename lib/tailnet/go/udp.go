package main

import (
	"errors"
	"io"
	"net"
	"net/netip"
	"sync"
	"sync/atomic"
	"time"

	"tailscale.com/ipn"
)

// datagramMax is the largest datagram a socket reads: a UDP payload's limit.
const datagramMax = 65535

// udpSocket is a UDP socket on the node's own tailnet address, with a goroutine
// that hands each datagram it receives to a callback.
type udpSocket struct {
	// n is the node the socket belongs to.
	n *node
	// conn is the socket inside the node's network stack.
	conn net.PacketConn
	// v6 tells the socket's family.
	v6 bool
	// local is the address and port the socket has.
	local netip.AddrPort
	// closed is set when the socket is closed.
	closed atomic.Bool
	// once makes closing happen once.
	once sync.Once
	// done is closed when the receiving goroutine has returned, which is when
	// the callback will not be called any more.
	done chan struct{}
}

// openUDP opens a socket on the node's own address of one family, on a free
// port. Datagrams that arrive are handed to `packet`, one at a time, from one
// goroutine; `data` is valid only during the call. A node that is not Running,
// or has no address of that family, is not running.
func (n *node) openUDP(v6 bool, packet func(from netip.AddrPort, data []byte)) (*udpSocket, error) {
	status, err := n.current(false)
	if err != nil {
		return nil, err
	}
	if status.BackendState != ipn.Running.String() {
		return nil, newKindError(kindNotRunning, "the node is not running (it is %s)", status.BackendState)
	}
	var own netip.Addr
	for _, ip := range status.TailscaleIPs {
		if ip.Is6() == v6 {
			own = ip
			break
		}
	}
	network, family := "udp4", "IPv4"
	if v6 {
		network, family = "udp6", "IPv6"
	}
	if !own.IsValid() {
		return nil, newKindError(kindNotRunning, "the node has no %s address on its tailnet", family)
	}

	conn, err := n.srv.ListenPacket(network, netip.AddrPortFrom(own, 0).String())
	if err != nil {
		return nil, n.failure("opening a UDP socket", err)
	}
	local, ok := conn.LocalAddr().(*net.UDPAddr)
	if !ok {
		conn.Close()
		return nil, newKindError(kindFailed, "the UDP socket has no address")
	}
	s := &udpSocket{
		n:     n,
		conn:  conn,
		v6:    v6,
		local: local.AddrPort(),
		done:  make(chan struct{}),
	}
	if err := n.addSocket(s); err != nil {
		conn.Close()
		return nil, err
	}
	go s.receive(packet)
	return s, nil
}

// addr returns the socket's own address and port.
func (s *udpSocket) addr() netip.AddrPort {
	return s.local
}

// receive reads datagrams until the socket is closed. An error that is not the
// socket's end (the network stack reports an ICMP error of an earlier send once)
// is not the end of the socket.
func (s *udpSocket) receive(packet func(from netip.AddrPort, data []byte)) {
	defer close(s.done)
	defer recoverLog("udp receive")
	buffer := make([]byte, datagramMax)
	for {
		length, from, err := s.conn.ReadFrom(buffer)
		if err != nil {
			if s.closed.Load() || errors.Is(err, io.EOF) || errors.Is(err, net.ErrClosed) {
				return
			}
			time.Sleep(5 * time.Millisecond)
			continue
		}
		sender, ok := from.(*net.UDPAddr)
		if !ok {
			continue
		}
		packet(sender.AddrPort(), buffer[:length])
	}
}

// send sends `data` to `to`, which must be of the socket's family, and reports
// whether it was handed to the network. It never blocks: the network stack's
// write of a datagram only queues it, and when the queue is full it fails
// instead of waiting (gVisor's UDP endpoint has no blocking write; the loop that
// waits for the endpoint to become writable is only entered on a would-block
// error, which a UDP send never returns), and a failure is a datagram dropped.
func (s *udpSocket) send(to netip.AddrPort, data []byte) bool {
	if s.closed.Load() {
		return false
	}
	address := to.Addr().Unmap()
	if address.Is6() != s.v6 || !address.IsValid() || to.Port() == 0 {
		return false
	}
	_, err := s.conn.WriteTo(data, net.UDPAddrFromAddrPort(netip.AddrPortFrom(address, to.Port())))
	return err == nil
}

// close closes the socket and returns once its callback has returned and will
// not be called again. It must not be called from the callback.
func (s *udpSocket) close() {
	s.once.Do(func() {
		s.closed.Store(true)
		s.conn.Close()
		s.n.forgetSocket(s)
	})
	<-s.done
}
