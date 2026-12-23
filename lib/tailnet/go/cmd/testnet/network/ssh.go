package network

import (
	"cmp"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"fmt"
	"io"
	"net"
	"os/exec"
	"syscall"
	"time"

	"golang.org/x/crypto/ssh"
)

// SSHServer runs the commands that SSH clients ask for, each as the shell's
// `-c COMMAND`, without a terminal. Whom it lets in is up to its [ssh.ServerConfig].
type SSHServer struct {
	// Config holds the host key and the authentication methods.
	Config *ssh.ServerConfig
	// Shell is the program that runs each command; empty means /bin/sh.
	Shell string
}

// NewHostKey makes a host key for an [ssh.ServerConfig].
func NewHostKey() (ssh.Signer, error) {
	_, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		return nil, err
	}
	return ssh.NewSignerFromKey(private)
}

// Serve accepts connections from ln until it is closed.
func (s *SSHServer) Serve(ln net.Listener) {
	for {
		conn, err := ln.Accept()
		if err != nil {
			return
		}
		go s.serve(conn)
	}
}

// serve handles one connection: its session channels, until it ends.
func (s *SSHServer) serve(conn net.Conn) {
	defer conn.Close()
	_, channels, requests, err := ssh.NewServerConn(conn, s.Config)
	if err != nil {
		return
	}
	// The commands end with the connection.
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go ssh.DiscardRequests(requests)
	for offer := range channels {
		if offer.ChannelType() != "session" {
			offer.Reject(ssh.UnknownChannelType, "only sessions are served")
			continue
		}
		channel, requests, err := offer.Accept()
		if err != nil {
			continue
		}
		go s.session(ctx, channel, requests)
	}
}

// session waits for the exec request of a channel and runs its command.
func (s *SSHServer) session(ctx context.Context, channel ssh.Channel, requests <-chan *ssh.Request) {
	defer channel.Close()
	for req := range requests {
		if req.Type != "exec" {
			if req.WantReply {
				req.Reply(false, nil)
			}
			continue
		}
		var request struct{ Command string }
		if ssh.Unmarshal(req.Payload, &request) != nil {
			req.Reply(false, nil)
			return
		}
		req.Reply(true, nil)
		go ssh.DiscardRequests(requests)
		s.run(ctx, channel, request.Command)
		return
	}
}

// run runs command with the channel as its standard input, output and error,
// then reports how it ended: its exit status, or the signal that killed it.
func (s *SSHServer) run(ctx context.Context, channel ssh.Channel, command string) {
	cmd := exec.CommandContext(ctx, cmp.Or(s.Shell, "/bin/sh"), "-c", command)
	cmd.Stdout = channel
	cmd.Stderr = channel.Stderr()
	// A command that left a child behind holds the pipes open: let go of them.
	cmd.WaitDelay = 2 * time.Second
	stdin, err := cmd.StdinPipe()
	if err == nil {
		err = cmd.Start()
	}
	if err != nil {
		fmt.Fprintf(channel.Stderr(), "%v\n", err)
		sendStatus(channel, 127)
		return
	}
	go func() {
		// Ends when the client sends no more, or when the command stopped reading.
		io.Copy(stdin, channel)
		stdin.Close()
	}()
	cmd.Wait()

	state := cmd.ProcessState
	if state == nil {
		sendStatus(channel, 255)
		return
	}
	if status, ok := state.Sys().(syscall.WaitStatus); ok && status.Signaled() {
		if name, ok := signalNames[status.Signal()]; ok {
			sendSignal(channel, name)
			return
		}
		sendStatus(channel, 128+int(status.Signal()))
		return
	}
	sendStatus(channel, state.ExitCode())
}

// signalNames are the signals SSH names, without their SIG prefix.
var signalNames = map[syscall.Signal]string{
	syscall.SIGABRT: "ABRT",
	syscall.SIGALRM: "ALRM",
	syscall.SIGFPE:  "FPE",
	syscall.SIGHUP:  "HUP",
	syscall.SIGILL:  "ILL",
	syscall.SIGINT:  "INT",
	syscall.SIGKILL: "KILL",
	syscall.SIGPIPE: "PIPE",
	syscall.SIGQUIT: "QUIT",
	syscall.SIGSEGV: "SEGV",
	syscall.SIGTERM: "TERM",
}

// sendStatus tells the client the command exited with code.
func sendStatus(channel ssh.Channel, code int) {
	channel.SendRequest("exit-status", false, ssh.Marshal(struct{ Status uint32 }{uint32(code)}))
}

// sendSignal tells the client the command was killed by the signal called name.
func sendSignal(channel ssh.Channel, name string) {
	channel.SendRequest("exit-signal", false, ssh.Marshal(struct {
		Signal     string
		CoreDumped bool
		Message    string
		Language   string
	}{Signal: name}))
}
