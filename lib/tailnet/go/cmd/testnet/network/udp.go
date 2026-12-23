package network

import (
	"errors"
	"net"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
)

// flow is the local socket one remote sender's datagrams go out of, and the
// replies come back to.
type flow struct {
	conn net.Conn
	// last is when a datagram last went either way, in Unix nanoseconds.
	last atomic.Int64
}

// forwarder carries the datagrams of a packet connection to one local address.
type forwarder struct {
	pc     net.PacketConn
	target string
	idle   time.Duration

	mu    sync.Mutex
	flows map[string]*flow
}

// ForwardUDP carries every datagram pc receives to the local address target,
// from one local socket per remote sender, and what comes back to that sender.
// A socket idle for idle is closed. It returns when pc is closed.
func ForwardUDP(pc net.PacketConn, target string, idle time.Duration) {
	f := &forwarder{pc: pc, target: target, idle: idle, flows: map[string]*flow{}}
	buf := make([]byte, 64<<10)
	for {
		size, from, err := pc.ReadFrom(buf)
		if err != nil {
			return
		}
		if fl := f.flowOf(from); fl != nil {
			fl.conn.Write(buf[:size])
		}
	}
}

// flowOf is the flow of the sender from, opened by its first datagram, with
// its activity noted; nil when no socket could be opened.
func (f *forwarder) flowOf(from net.Addr) *flow {
	name := from.String()
	f.mu.Lock()
	defer f.mu.Unlock()
	fl := f.flows[name]
	if fl == nil {
		conn, err := net.Dial("udp", f.target)
		if err != nil {
			return nil
		}
		fl = &flow{conn: conn}
		f.flows[name] = fl
		go f.reply(name, from, fl)
	}
	fl.last.Store(time.Now().UnixNano())
	return fl
}

// reply sends what fl's socket receives back to the sender, until the flow
// has been idle for too long or its socket failed.
func (f *forwarder) reply(name string, to net.Addr, fl *flow) {
	buf := make([]byte, 64<<10)
	for {
		fl.conn.SetReadDeadline(time.Unix(0, fl.last.Load()).Add(f.idle))
		size, err := fl.conn.Read(buf)
		if err == nil {
			fl.last.Store(time.Now().UnixNano())
			f.pc.WriteTo(buf[:size], to)
			continue
		}
		var timeout net.Error
		switch {
		case errors.As(err, &timeout) && timeout.Timeout():
			if f.expire(name, fl) {
				return
			}
		case errors.Is(err, syscall.ECONNREFUSED):
			// Nothing listened at the target for an earlier datagram.
		default:
			f.drop(name, fl)
			return
		}
	}
}

// expire drops fl when it has been idle for the whole time, and reports whether it did.
func (f *forwarder) expire(name string, fl *flow) bool {
	f.mu.Lock()
	defer f.mu.Unlock()
	if time.Since(time.Unix(0, fl.last.Load())) < f.idle {
		return false
	}
	delete(f.flows, name)
	fl.conn.Close()
	return true
}

// drop closes fl, whose socket failed.
func (f *forwarder) drop(name string, fl *flow) {
	f.mu.Lock()
	defer f.mu.Unlock()
	delete(f.flows, name)
	fl.conn.Close()
}
