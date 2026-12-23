package main

import (
	"context"
	"errors"
	"fmt"
	"net"
	"os"
	"strings"
)

// The kinds of failure the C interface reports. The Rust side matches on these
// strings, so they never change.
const (
	// kindUnreachable is no answer, or one that came too late.
	kindUnreachable = "unreachable"
	// kindRefused is a computer that answered that nothing listens on the port.
	kindRefused = "refused"
	// kindDenied is a login the computer, or the person asked, refused.
	kindDenied = "denied"
	// kindHostKey is a host key the tailnet does not vouch for.
	kindHostKey = "host_key"
	// kindNotRunning is a node that is not up.
	kindNotRunning = "not_running"
	// kindClosed is a thing closed while the call ran.
	kindClosed = "closed"
	// kindFailed is everything else.
	kindFailed = "failed"
)

// kindError is a failure with the kind the C interface reports it under and an
// English sentence naming what failed.
type kindError struct {
	kind    string
	message string
}

// Error returns the message.
func (e *kindError) Error() string {
	return e.message
}

// newKindError builds a kindError whose message is formatted.
func newKindError(kind, format string, args ...any) *kindError {
	return &kindError{kind: kind, message: fmt.Sprintf(format, args...)}
}

// closedError is the failure of a call whose subject was closed meanwhile.
func closedError(what string) *kindError {
	return newKindError(kindClosed, "%s was closed", what)
}

// asKind returns err as a kindError: its own when it is one, else a `failed`
// one carrying its text.
func asKind(err error) *kindError {
	var kind *kindError
	if errors.As(err, &kind) {
		return kind
	}
	return &kindError{kind: kindFailed, message: err.Error()}
}

// isTimeout reports whether err says an operation ran out of time, however the
// layer it came from spells that.
func isTimeout(err error) bool {
	if errors.Is(err, context.DeadlineExceeded) || errors.Is(err, os.ErrDeadlineExceeded) {
		return true
	}
	var netErr net.Error
	if errors.As(err, &netErr) && netErr.Timeout() {
		return true
	}
	text := strings.ToLower(err.Error())
	return strings.Contains(text, "timed out") || strings.Contains(text, "timeout")
}

// recoverLog is deferred by every goroutine this library starts and by every
// exported entry: a panic is logged, never allowed to cross into the process.
func recoverLog(what string) {
	if found := recover(); found != nil {
		logf(levelError, "%s panicked: %v", what, found)
	}
}
