package main

import (
	"fmt"
	"log"
	"strings"
	"sync/atomic"
)

// The levels the log callback receives, as the C interface numbers them.
const (
	levelError = 0
	levelWarn  = 1
	levelInfo  = 2
	levelDebug = 3
)

// sink is where lines go: the log callback of the process, as a Go function.
type sink func(level int, text string)

// logging is the process's one log destination and how chatty it wants the
// backend to be.
var logging struct {
	sink    atomic.Pointer[sink]
	verbose atomic.Bool
}

// setSink points the log at `to`, or at nothing when it is nil. With `verbose`
// the debug lines come too, the backend's own chatter among them. The standard
// logger, which parts of the backend still write to, follows.
func setSink(to sink, verbose bool) {
	logging.verbose.Store(verbose)
	if to == nil {
		logging.sink.Store(nil)
		log.SetOutput(discard{})
		return
	}
	logging.sink.Store(&to)
	log.SetFlags(0)
	log.SetOutput(standardLog{})
}

// logf sends one formatted line at `level`, unless nothing listens or it is a
// debug line nobody asked for. Nothing is formatted in either case.
func logf(level int, format string, args ...any) {
	to := logging.sink.Load()
	if to == nil || (level >= levelDebug && !logging.verbose.Load()) {
		return
	}
	(*to)(level, fmt.Sprintf(format, args...))
}

// backendLogf is the logger handed to the node's backend. It is as quiet as
// the log is.
func backendLogf(format string, args ...any) {
	logf(levelDebug, format, args...)
}

// userLogf is the logger handed to the node for lines meant for a person. They
// carry sign-in links, which reach the app in the node's status instead, so
// they are only debug lines here.
func userLogf(format string, args ...any) {
	logf(levelDebug, format, args...)
}

// standardLog is the writer of the standard logger: one debug line per write.
type standardLog struct{}

// Write logs `data` as one line.
func (standardLog) Write(data []byte) (int, error) {
	logf(levelDebug, "%s", strings.TrimRight(string(data), "\n"))
	return len(data), nil
}

// discard is the writer of the standard logger while nothing listens.
type discard struct{}

// Write drops `data`.
func (discard) Write(data []byte) (int, error) {
	return len(data), nil
}
