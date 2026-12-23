// Package network is a tailnet that lives in one process: a fake control
// server, a DERP and STUN server, and tsnet peers that join it. The tests of
// the library and the `testnet` command run against it, so that no real
// tailnet is ever needed.
package network

import (
	"bytes"
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"strconv"
	"sync"
	"time"

	"tailscale.com/derp/derpserver"
	"tailscale.com/ipn/store/mem"
	"tailscale.com/net/netns"
	"tailscale.com/net/stun"
	"tailscale.com/tailcfg"
	"tailscale.com/tsnet"
	"tailscale.com/tstest/integration/testcontrol"
	"tailscale.com/types/key"
	"tailscale.com/types/logger"
)

// Options say how a [Network] is reachable and how its logins behave.
type Options struct {
	// Host is the address clients reach this machine at; empty means 127.0.0.1.
	Host string
	// Port is the control server's port; zero means any free one.
	Port int
	// Approve makes new nodes wait for [Network.Approve] before they join.
	Approve bool
	// Auto completes every login as soon as its node asks for the result,
	// instead of waiting for someone to open the sign-in URL.
	Auto bool
	// Logf receives the servers' logs; nil discards them.
	Logf logger.Logf
}

// Network is a running tailnet: a control server that signs nodes in, and the
// relay servers they reach each other through.
type Network struct {
	url     string
	control *testcontrol.Server
	logf    logger.Logf

	mu      sync.Mutex
	closers []func()
	peers   []*tsnet.Server
}

// Start runs a network. It turns off netns for the whole process, as tsnet's
// own tests do, because every node here shares one host.
func Start(o Options) (*Network, error) {
	netns.SetEnabled(false)
	host := o.Host
	if host == "" {
		host = "127.0.0.1"
	}
	logf := o.Logf
	if logf == nil {
		logf = logger.Discard
	}
	n := &Network{logf: logf}
	bind := bindHost(host)

	derpMap, err := n.startDERP(host, bind)
	if err != nil {
		return nil, err
	}

	ln, err := net.Listen("tcp", net.JoinHostPort(bind, strconv.Itoa(o.Port)))
	if err != nil {
		n.Close()
		return nil, fmt.Errorf("listening for control: %w", err)
	}
	n.url = "http://" + net.JoinHostPort(host, strconv.Itoa(ln.Addr().(*net.TCPAddr).Port))

	control := &testcontrol.Server{
		Logf:               logf,
		DERPMap:            derpMap,
		DNSConfig:          &tailcfg.DNSConfig{Proxied: true},
		MagicDNSDomain:     "tail-scale.ts.net",
		RequireAuth:        true,
		RequireMachineAuth: o.Approve,
		AllNodesSameUser:   true,
		AllOnline:          true,
		ExplicitBaseURL:    n.url,
	}
	if o.Auto {
		control.MaybeRejectRequest = n.completeFollowups
	}
	n.control = control

	mux := http.NewServeMux()
	for _, path := range []string{"/key", "/generate_204", "/ts2021", "/machine/", "/c2n/"} {
		mux.Handle(path, control)
	}
	mux.HandleFunc("/auth/", n.serveAuth)
	mux.HandleFunc("/approve", n.serveApprove)
	srv := &http.Server{Handler: mux}
	go srv.Serve(ln)
	n.onClose(func() { srv.Close() })
	return n, nil
}

// bindHost is the address the servers listen on for clients that reach this
// machine at host: only the loopback when host is one, else every interface,
// because the clients then come from another device or an emulator.
func bindHost(host string) string {
	if ip, err := netip.ParseAddr(host); err == nil && ip.IsLoopback() {
		return host
	}
	return ""
}

// URL is the control server's address, which nodes take as their control URL.
func (n *Network) URL() string {
	return n.url
}

// Complete finishes the login that a sign-in URL (or its path) belongs to, as
// opening it in a browser does, and reports whether the URL was a known one.
func (n *Network) Complete(url string) bool {
	return n.control.CompleteAuth(url)
}

// Approve admits every node that waits for approval.
func (n *Network) Approve() {
	for _, node := range n.control.AllNodes() {
		if !node.MachineAuthorized {
			n.approve(node.Key)
		}
	}
}

// approve admits the node with key k and reports whether control knew it.
func (n *Network) approve(k key.NodePublic) bool {
	return n.control.CompleteDeviceApproval(n.url, n.url+"/admin", &k)
}

// Close stops the servers and every peer that [Network.Join] started.
func (n *Network) Close() {
	n.mu.Lock()
	peers, closers := n.peers, n.closers
	n.peers, n.closers = nil, nil
	n.mu.Unlock()
	for _, p := range peers {
		p.Close()
	}
	for i := len(closers) - 1; i >= 0; i-- {
		closers[i]()
	}
}

// onClose registers what [Network.Close] runs.
func (n *Network) onClose(f func()) {
	n.mu.Lock()
	n.closers = append(n.closers, f)
	n.mu.Unlock()
}

// serveAuth completes the login of the sign-in URL that was opened.
func (n *Network) serveAuth(w http.ResponseWriter, r *http.Request) {
	if !n.Complete(r.URL.Path) {
		http.NotFound(w, r)
		return
	}
	w.Header().Set("Content-Type", "text/plain; charset=utf-8")
	io.WriteString(w, "Signed in\n")
}

// serveApprove admits every node that waits for approval.
func (n *Network) serveApprove(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		http.Error(w, "POST required", http.StatusMethodNotAllowed)
		return
	}
	n.Approve()
	w.WriteHeader(http.StatusNoContent)
}

// completeFollowups completes the login that a node's follow-up registration
// waits for, before control starts to wait for it. It never rejects a request.
func (n *Network) completeFollowups(r *http.Request) (status int, retryAfter, msg string) {
	if r.URL.Path != "/machine/register" {
		return 0, "", ""
	}
	body, err := io.ReadAll(io.LimitReader(r.Body, 1<<20))
	r.Body.Close()
	r.Body = io.NopCloser(bytes.NewReader(body))
	if err != nil {
		return 0, "", ""
	}
	var req tailcfg.RegisterRequest
	if json.Unmarshal(body, &req) == nil && req.Followup != "" {
		n.Complete(req.Followup)
	}
	return 0, "", ""
}

// startDERP runs the DERP and STUN servers that nodes reach at host, listening
// on bind, and returns the map that names them.
func (n *Network) startDERP(host, bind string) (*tailcfg.DERPMap, error) {
	ln, err := net.Listen("tcp", net.JoinHostPort(bind, "0"))
	if err != nil {
		return nil, fmt.Errorf("listening for DERP: %w", err)
	}
	d := derpserver.New(key.NewNode(), n.logf)
	httpsrv := httptest.NewUnstartedServer(derpserver.AddWebSocketSupport(d, derpserver.Handler(d)))
	httpsrv.Listener.Close()
	httpsrv.Listener = ln
	httpsrv.Config.ErrorLog = logger.StdLogger(n.logf)
	httpsrv.Config.TLSNextProto = make(map[string]func(*http.Server, *tls.Conn, http.Handler))
	httpsrv.StartTLS()
	n.onClose(func() {
		httpsrv.CloseClientConnections()
		httpsrv.Close()
		d.Close()
	})

	pc, err := net.ListenPacket("udp4", net.JoinHostPort(bind, "0"))
	if err != nil {
		n.Close()
		return nil, fmt.Errorf("listening for STUN: %w", err)
	}
	n.onClose(func() { pc.Close() })
	go serveSTUN(pc)

	return &tailcfg.DERPMap{
		Regions: map[tailcfg.DERPRegionID]*tailcfg.DERPRegion{
			1: {
				RegionID:   1,
				RegionCode: "test",
				Nodes: []*tailcfg.DERPNode{{
					Name:             "t1",
					RegionID:         1,
					HostName:         host,
					IPv4:             host,
					IPv6:             "none",
					STUNPort:         pc.LocalAddr().(*net.UDPAddr).Port,
					DERPPort:         ln.Addr().(*net.TCPAddr).Port,
					InsecureForTests: true,
					STUNTestIP:       host,
				}},
			},
		},
	}, nil
}

// serveSTUN answers binding requests on pc until it is closed.
func serveSTUN(pc net.PacketConn) {
	buf := make([]byte, 64<<10)
	for {
		size, from, err := pc.ReadFrom(buf)
		if err != nil {
			if errors.Is(err, net.ErrClosed) {
				return
			}
			continue
		}
		packet := buf[:size]
		if !stun.Is(packet) {
			continue
		}
		txid, err := stun.ParseBindingRequest(packet)
		if err != nil {
			continue
		}
		src := from.(*net.UDPAddr).AddrPort()
		pc.WriteTo(stun.Response(txid, netip.AddrPortFrom(src.Addr().Unmap(), src.Port())), from)
	}
}

// Join starts a tsnet node called name that keeps its files in dir, signs it
// in (and approves it when the network wants approval) and returns once it
// is running and connected to the relay. [Network.Close] closes it.
func (n *Network) Join(name, dir string) (*tsnet.Server, error) {
	srv := &tsnet.Server{
		Dir:        dir,
		ControlURL: n.url,
		Hostname:   name,
		Store:      new(mem.Store),
		Ephemeral:  true,
		Logf:       logger.Discard,
		UserLogf:   logger.Discard,
	}
	n.mu.Lock()
	n.peers = append(n.peers, srv)
	n.mu.Unlock()

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	lc, err := srv.LocalClient()
	if err != nil {
		return nil, fmt.Errorf("starting %s: %w", name, err)
	}
	for {
		st, err := lc.StatusWithoutPeers(ctx)
		if err != nil {
			return nil, fmt.Errorf("asking %s for its status: %w", name, err)
		}
		switch {
		case st.BackendState == "Running" && len(st.TailscaleIPs) > 0:
			return srv, waitRelay(ctx, srv, name)
		case st.AuthURL != "":
			n.Complete(st.AuthURL)
		case st.BackendState == "NeedsMachineAuth" && st.Self != nil:
			n.approve(st.Self.PublicKey)
		}
		select {
		case <-ctx.Done():
			return nil, fmt.Errorf("%s did not join: %w", name, ctx.Err())
		case <-time.After(50 * time.Millisecond):
		}
	}
}

// Remove makes the node whose key is `observer` see `peer` leave the tailnet,
// as it does when the peer is deleted: the peer is gone from its netmap
// without the peer being stopped.
func (n *Network) Remove(observer key.NodePublic, peer *tsnet.Server) error {
	lc, err := peer.LocalClient()
	if err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	st, err := lc.StatusWithoutPeers(ctx)
	if err != nil {
		return err
	}
	if st.Self == nil {
		return errors.New("the peer has no node of its own yet")
	}
	removal := &tailcfg.MapResponse{PeersRemoved: []tailcfg.NodeID{st.Self.NodeID}}
	if !n.control.AddRawMapResponse(observer, removal) {
		return errors.New("the observer is not connected to the control server")
	}
	return nil
}

// waitRelay returns once srv has a home DERP connection that carried a frame:
// until then the relay drops what other nodes send it.
func waitRelay(ctx context.Context, srv *tsnet.Server, name string) error {
	health := srv.Sys().HealthTracker.Get()
	sock := srv.Sys().MagicSock.Get()
	for {
		if r := sock.GetLastNetcheckReport(ctx); r != nil && r.PreferredDERP != 0 &&
			!health.GetDERPRegionReceivedTime(r.PreferredDERP).IsZero() {
			return nil
		}
		select {
		case <-ctx.Done():
			return fmt.Errorf("%s did not reach the relay: %w", name, ctx.Err())
		case <-time.After(20 * time.Millisecond):
		}
	}
}
