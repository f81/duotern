// Package main builds the C library that embeds a Tailscale node: tsnet behind
// the interface of stn.h. The node, its UDP sockets and its SSH connections are
// in node.go, udp.go and ssh.go, which know nothing of C; this file is the C
// boundary: handle tables, callbacks into C, and the exported functions.
package main

/*
#cgo CFLAGS: -I${SRCDIR}
#define STN_EXPORTING
#include <stdint.h>
#include <stdlib.h>
#include "stn.h"

// The callbacks are called through these: cgo cannot call a C function pointer
// itself. They are static inline because this preamble is compiled twice.

static inline void stn_call_log(stn_log_fn fn, int32_t level, const char *text) {
	fn(level, text);
}

static inline void stn_call_status(stn_status_fn fn, void *ctx, const char *json) {
	fn(ctx, json);
}

static inline void stn_call_packet(stn_packet_fn fn, void *ctx, const uint8_t *from, const uint8_t *data, int32_t len) {
	fn(ctx, from, data, len);
}

static inline char *stn_call_ask(stn_ask_fn fn, void *ctx, const char *json) {
	return fn(ctx, json);
}
*/
import "C"

import (
	"encoding/json"
	"net/netip"
	"os"
	"sync"
	"syscall"
	"unsafe"
)

// table maps the handles handed to C to the objects behind them. A handle is
// never 0 and never reused, so one that was closed stays unknown.
type table[T any] struct {
	mu    sync.RWMutex
	last  uint64
	items map[uint64]*T
}

// add stores `item` and returns its new handle.
func (t *table[T]) add(item *T) uint64 {
	t.mu.Lock()
	defer t.mu.Unlock()
	if t.items == nil {
		t.items = make(map[uint64]*T)
	}
	t.last++
	t.items[t.last] = item
	return t.last
}

// get returns the object of a handle, or nil.
func (t *table[T]) get(handle uint64) *T {
	t.mu.RLock()
	defer t.mu.RUnlock()
	return t.items[handle]
}

// remove forgets a handle and returns its object, or nil.
func (t *table[T]) remove(handle uint64) *T {
	t.mu.Lock()
	defer t.mu.Unlock()
	item := t.items[handle]
	delete(t.items, handle)
	return item
}

// removeWhere forgets every handle whose object `match`es.
func (t *table[T]) removeWhere(match func(*T) bool) {
	t.mu.Lock()
	defer t.mu.Unlock()
	for handle, item := range t.items {
		if match(item) {
			delete(t.items, handle)
		}
	}
}

// The handles C holds.
var (
	nodes table[node]
	socks table[udpSocket]
	conns table[sshConn]
)

// wireError is the JSON an error is handed to C as.
type wireError struct {
	Kind    string `json:"kind"`
	Message string `json:"message"`
}

// reset sets `*errp` to NULL, so that C finds it so after a success.
func reset(errp **C.char) {
	if errp != nil {
		*errp = nil
	}
}

// fail sets `*errp` to a malloc'd description of `err`, when C wants one.
func fail(errp **C.char, err error) {
	if errp == nil {
		return
	}
	kind := asKind(err)
	text, _ := json.Marshal(wireError{Kind: kind.kind, Message: kind.message})
	*errp = C.CString(string(text))
}

// catch is deferred by every export: a panic is logged and becomes a failure
// instead of crossing into C. `undo` sets the results of a failed call.
func catch(what string, errp **C.char, undo func()) {
	if found := recover(); found != nil {
		logf(levelError, "%s panicked: %v", what, found)
		undo()
		fail(errp, newKindError(kindFailed, "%s failed unexpectedly: %v", what, found))
	}
}

// parse reads the JSON string `text` from C into `into`.
func parse(text *C.char, into any) error {
	if err := json.Unmarshal([]byte(C.GoString(text)), into); err != nil {
		return newKindError(kindFailed, "the configuration is not valid: %v", err)
	}
	return nil
}

// stn_abi returns the version of the interface.
//
//export stn_abi
func stn_abi() C.int32_t {
	return C.STN_ABI
}

// stn_free frees a string the library returned.
//
//export stn_free
func stn_free(text *C.char) {
	C.free(unsafe.Pointer(text))
}

// stn_log_to sends the log to a C callback.
//
//export stn_log_to
func stn_log_to(log C.stn_log_fn, verbose C.int32_t) {
	defer recoverLog("stn_log_to")
	if log == nil {
		setSink(nil, false)
		return
	}
	setSink(func(level int, text string) {
		line := C.CString(text)
		C.stn_call_log(log, C.int32_t(level), line)
		C.free(unsafe.Pointer(line))
	}, verbose != 0)
}

// stn_open opens a node.
//
//export stn_open
func stn_open(settings *C.char, status C.stn_status_fn, ctx unsafe.Pointer, errp **C.char) (handle C.uint64_t) {
	reset(errp)
	defer catch("stn_open", errp, func() { handle = 0 })
	var cfg config
	if err := parse(settings, &cfg); err != nil {
		fail(errp, err)
		return 0
	}
	if status == nil {
		fail(errp, newKindError(kindFailed, "a node needs a status callback"))
		return 0
	}
	n, err := openNode(cfg, func(text string) {
		snapshot := C.CString(text)
		C.stn_call_status(status, ctx, snapshot)
		C.free(unsafe.Pointer(snapshot))
	})
	if err != nil {
		fail(errp, err)
		return 0
	}
	return C.uint64_t(nodes.add(n))
}

// stn_login begins a new interactive login.
//
//export stn_login
func stn_login(handle C.uint64_t, errp **C.char) (status C.int32_t) {
	reset(errp)
	defer catch("stn_login", errp, func() { status = -1 })
	n := nodes.get(uint64(handle))
	if n == nil {
		fail(errp, closedError("the node"))
		return -1
	}
	if err := n.login(); err != nil {
		fail(errp, err)
		return -1
	}
	return 0
}

// stn_logout signs the node out.
//
//export stn_logout
func stn_logout(handle C.uint64_t, errp **C.char) (status C.int32_t) {
	reset(errp)
	defer catch("stn_logout", errp, func() { status = -1 })
	n := nodes.get(uint64(handle))
	if n == nil {
		fail(errp, closedError("the node"))
		return -1
	}
	if err := n.logout(); err != nil {
		fail(errp, err)
		return -1
	}
	return 0
}

// stn_close closes a node, its sockets and its SSH connections.
//
//export stn_close
func stn_close(handle C.uint64_t) {
	defer recoverLog("stn_close")
	n := nodes.remove(uint64(handle))
	if n == nil {
		return
	}
	n.close()
	socks.removeWhere(func(s *udpSocket) bool { return s.n == n })
	conns.removeWhere(func(c *sshConn) bool { return c.n == n })
}

// stn_link_changed tells the nodes that the network may have changed.
//
//export stn_link_changed
func stn_link_changed() {
	go func() {
		defer recoverLog("stn_link_changed")
		linkChanged()
	}()
}

// stn_udp_open opens a UDP socket on a node.
//
//export stn_udp_open
func stn_udp_open(owner C.uint64_t, v6 C.int32_t, packet C.stn_packet_fn, ctx unsafe.Pointer, errp **C.char) (handle C.uint64_t) {
	reset(errp)
	defer catch("stn_udp_open", errp, func() { handle = 0 })
	n := nodes.get(uint64(owner))
	if n == nil {
		fail(errp, closedError("the node"))
		return 0
	}
	if packet == nil {
		fail(errp, newKindError(kindFailed, "a socket needs a packet callback"))
		return 0
	}
	s, err := n.openUDP(v6 != 0, func(from netip.AddrPort, data []byte) {
		var address [18]byte
		ip := from.Addr().As16()
		copy(address[:16], ip[:])
		address[16] = byte(from.Port() >> 8)
		address[17] = byte(from.Port())
		var none byte
		payload := &none
		if len(data) > 0 {
			payload = &data[0]
		}
		C.stn_call_packet(packet, ctx, (*C.uint8_t)(unsafe.Pointer(&address[0])), (*C.uint8_t)(unsafe.Pointer(payload)), C.int32_t(len(data)))
	})
	if err != nil {
		fail(errp, err)
		return 0
	}
	return C.uint64_t(socks.add(s))
}

// stn_udp_send sends a datagram, or drops it.
//
//export stn_udp_send
func stn_udp_send(socket C.uint64_t, to *C.uint8_t, data *C.uint8_t, length C.int32_t) (status C.int32_t) {
	defer catch("stn_udp_send", nil, func() { status = -1 })
	s := socks.get(uint64(socket))
	if s == nil || to == nil || length < 0 || (data == nil && length > 0) {
		return -1
	}
	address := unsafe.Slice((*byte)(unsafe.Pointer(to)), 18)
	var ip [16]byte
	copy(ip[:], address[:16])
	port := uint16(address[16])<<8 | uint16(address[17])
	var payload []byte
	if length > 0 {
		payload = unsafe.Slice((*byte)(unsafe.Pointer(data)), int(length))
	}
	if !s.send(netip.AddrPortFrom(netip.AddrFrom16(ip), port), payload) {
		return -1
	}
	return 0
}

// stn_udp_close closes a socket.
//
//export stn_udp_close
func stn_udp_close(socket C.uint64_t) {
	defer recoverLog("stn_udp_close")
	if s := socks.remove(uint64(socket)); s != nil {
		s.close()
	}
}

// stn_ssh_new prepares an SSH connection.
//
//export stn_ssh_new
func stn_ssh_new(owner C.uint64_t, settings *C.char, ask C.stn_ask_fn, ctx unsafe.Pointer, errp **C.char) (handle C.uint64_t) {
	reset(errp)
	defer catch("stn_ssh_new", errp, func() { handle = 0 })
	n := nodes.get(uint64(owner))
	if n == nil {
		fail(errp, closedError("the node"))
		return 0
	}
	var cfg sshConfig
	if err := parse(settings, &cfg); err != nil {
		fail(errp, err)
		return 0
	}
	if ask == nil {
		fail(errp, newKindError(kindFailed, "a login needs an ask callback"))
		return 0
	}
	c, err := n.newSSH(cfg, func(q question) (string, bool) {
		text, err := json.Marshal(q)
		if err != nil {
			return "", false
		}
		line := C.CString(string(text))
		answer := C.stn_call_ask(ask, ctx, line)
		C.free(unsafe.Pointer(line))
		if answer == nil {
			return "", false
		}
		defer C.free(unsafe.Pointer(answer))
		return C.GoString(answer), true
	})
	if err != nil {
		fail(errp, err)
		return 0
	}
	return C.uint64_t(conns.add(c))
}

// stn_ssh_login reaches the host and logs in.
//
//export stn_ssh_login
func stn_ssh_login(ssh C.uint64_t, errp **C.char) (status C.int32_t) {
	reset(errp)
	defer catch("stn_ssh_login", errp, func() { status = -1 })
	c := conns.get(uint64(ssh))
	if c == nil {
		fail(errp, closedError("the SSH connection"))
		return -1
	}
	if err := c.login(); err != nil {
		fail(errp, err)
		return -1
	}
	return 0
}

// adopt wraps a descriptor C handed over in a file, or returns nil for -1. The
// descriptor is made non-blocking, so that closing the file ends a read or a
// write that is blocked on it.
func adopt(fd C.int32_t, name string) *os.File {
	if fd < 0 {
		return nil
	}
	syscall.SetNonblock(int(fd), true)
	return os.NewFile(uintptr(fd), name)
}

// stn_ssh_run runs a command and waits for it.
//
//export stn_ssh_run
func stn_ssh_run(ssh C.uint64_t, command *C.char, in, out, errFD C.int32_t, errp **C.char) (status C.int32_t) {
	reset(errp)
	files := []*os.File{adopt(in, "stn-in"), adopt(out, "stn-out"), adopt(errFD, "stn-err")}
	defer catch("stn_ssh_run", errp, func() {
		status = -1
		for _, file := range files {
			if file != nil {
				file.Close()
			}
		}
	})
	c := conns.get(uint64(ssh))
	if c == nil {
		for _, file := range files {
			if file != nil {
				file.Close()
			}
		}
		fail(errp, closedError("the SSH connection"))
		return -1
	}
	code, err := c.run(C.GoString(command), files[0], files[1], files[2])
	if err != nil {
		fail(errp, err)
		return -1
	}
	return C.int32_t(code)
}

// stn_ssh_close closes an SSH connection.
//
//export stn_ssh_close
func stn_ssh_close(ssh C.uint64_t) {
	defer recoverLog("stn_ssh_close")
	if c := conns.remove(uint64(ssh)); c != nil {
		c.close()
	}
}

// main is required of a c-shared library and never runs.
func main() {}
