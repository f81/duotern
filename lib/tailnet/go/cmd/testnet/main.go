// Command testnet runs a tailnet in one process for developing and testing
// against: a fake control server, a DERP and STUN server, and one peer that
// serves SSH on port 22 and carries chosen UDP ports to local addresses. It
// prints one JSON line when it is ready and runs until its standard input
// closes.
package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net/netip"
	"os"
	"strconv"
	"strings"
	"time"

	"golang.org/x/crypto/ssh"
	"tailscale.com/hostinfo"
	"tailscale.com/tailcfg"

	"stencil.so/tailnet/cmd/testnet/network"
)

// idle is how long a carried UDP flow may stay quiet before its socket is closed.
const idle = 2 * time.Minute

// forward is one UDP port of the peer, carried to a local address.
type forward struct {
	port   uint16
	target string
}

// forwards collects the repeatable -udp flag, each `PORT=ADDRESS`.
type forwards []forward

// String implements [flag.Value].
func (f *forwards) String() string {
	parts := make([]string, len(*f))
	for i, one := range *f {
		parts[i] = fmt.Sprintf("%d=%s", one.port, one.target)
	}
	return strings.Join(parts, ",")
}

// Set implements [flag.Value].
func (f *forwards) Set(value string) error {
	port, target, ok := strings.Cut(value, "=")
	if !ok || target == "" {
		return fmt.Errorf("%q is not PORT=ADDRESS", value)
	}
	number, err := strconv.ParseUint(port, 10, 16)
	if err != nil {
		return fmt.Errorf("%q is not a port", port)
	}
	*f = append(*f, forward{port: uint16(number), target: target})
	return nil
}

// ready is the line printed once the network is up.
type ready struct {
	Control string    `json:"control"`
	Peer    readyPeer `json:"peer"`
}

// readyPeer says how to reach the peer.
type readyPeer struct {
	Name string `json:"name"`
	IP   string `json:"ip"`
	IP6  string `json:"ip6"`
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, "testnet:", err)
		os.Exit(1)
	}
}

// run starts the network and its peer, announces them and waits for standard input to close.
func run() error {
	host := flag.String("host", "127.0.0.1", "the address clients reach this machine at")
	port := flag.Int("port", 0, "the control server's port; 0 for any free one")
	peerName := flag.String("peer", "spark", "the peer's name")
	peerOS := flag.String("peer-os", "linux", "the operating system the peer's hostinfo says")
	sshUser := flag.String("ssh-user", "me", "the account the peer's SSH server lets in")
	sshPassword := flag.String("ssh-password", "", "the account's password; empty takes any login of the user")
	sshShell := flag.String("ssh-shell", "/bin/sh", "the program that runs each command, as PATH -c COMMAND")
	approve := flag.Bool("approve", false, "new nodes wait until POST /approve")
	auto := flag.Bool("auto", false, "logins complete by themselves")
	var udp forwards
	flag.Var(&udp, "udp", "carry one UDP port of the peer to a local address, as PORT=ADDRESS (repeatable)")
	flag.Parse()

	// This process holds one node: the peer.
	hostinfo.RegisterHostinfoNewHook(func(info *tailcfg.Hostinfo) { info.OS = *peerOS })

	tailnet, err := network.Start(network.Options{Host: *host, Port: *port, Approve: *approve, Auto: *auto})
	if err != nil {
		return err
	}
	defer tailnet.Close()

	dir, err := os.MkdirTemp("", "testnet-")
	if err != nil {
		return err
	}
	defer os.RemoveAll(dir)
	peer, err := tailnet.Join(*peerName, dir)
	if err != nil {
		return err
	}
	ip4, ip6 := peer.TailscaleIPs()

	for _, one := range udp {
		for _, ip := range []netip.Addr{ip4, ip6} {
			if !ip.IsValid() {
				continue
			}
			pc, err := peer.ListenPacket("udp", netip.AddrPortFrom(ip, one.port).String())
			if err != nil {
				return fmt.Errorf("carrying UDP port %d: %w", one.port, err)
			}
			go network.ForwardUDP(pc, one.target, idle)
		}
	}

	config := &ssh.ServerConfig{}
	hostKey, err := network.NewHostKey()
	if err != nil {
		return err
	}
	config.AddHostKey(hostKey)
	if *sshPassword == "" {
		config.NoClientAuth = true
		config.NoClientAuthCallback = func(conn ssh.ConnMetadata) (*ssh.Permissions, error) {
			if conn.User() != *sshUser {
				return nil, fmt.Errorf("no account %q", conn.User())
			}
			return &ssh.Permissions{}, nil
		}
	} else {
		config.PasswordCallback = func(conn ssh.ConnMetadata, password []byte) (*ssh.Permissions, error) {
			if conn.User() != *sshUser || string(password) != *sshPassword {
				return nil, fmt.Errorf("login refused for %q", conn.User())
			}
			return &ssh.Permissions{}, nil
		}
	}
	listener, err := peer.Listen("tcp", ":22")
	if err != nil {
		return fmt.Errorf("serving SSH: %w", err)
	}
	go (&network.SSHServer{Config: config, Shell: *sshShell}).Serve(listener)

	line, err := json.Marshal(ready{
		Control: tailnet.URL(),
		Peer:    readyPeer{Name: *peerName, IP: ip4.String(), IP6: ip6.String()},
	})
	if err != nil {
		return err
	}
	fmt.Println(string(line))

	_, err = io.Copy(io.Discard, os.Stdin)
	return err
}
