package main

import (
	"bytes"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/pem"
	"fmt"
	"io"
	"net"
	"net/netip"
	"os"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"golang.org/x/crypto/ssh"
	"tailscale.com/tsnet"

	"stencil.so/tailnet/cmd/testnet/network"
)

// checkBanner is what Tailscale SSH shows before it lets a user in once they
// confirmed on the web page `url`.
func checkBanner(url string) string {
	return "# Tailscale SSH requires an additional check.\r\n# To authenticate, visit: " + url + "\r\n"
}

// sshHost is a tailnet with a node of the library under test and a peer that
// serves SSH on ports the tests choose.
type sshHost struct {
	t       *testing.T
	network *network.Network
	node    *testNode
	server  *tsnet.Server
	ip      netip.Addr
	hostKey ssh.Signer
	// next is the port the next server takes.
	next uint16
}

// newSSHHost joins a peer called spark and a signed-in node to a new network.
func newSSHHost(t *testing.T) *sshHost {
	t.Helper()
	tailnet := startNetwork(t, network.Options{})
	server, err := tailnet.Join("spark", t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	ip, _ := server.TailscaleIPs()
	hostKey, err := network.NewHostKey()
	if err != nil {
		t.Fatal(err)
	}
	n := openTestNode(t, tailnet, t.TempDir(), "phone")
	n.signIn(t)
	n.watch.await(t, "the node listing spark", func(s reported) bool { return hasPeer(s, "spark") })
	return &sshHost{t: t, network: tailnet, node: n, server: server, ip: ip, hostKey: hostKey, next: 2200}
}

// vouched is the host key line of the peer's servers, as the tailnet vouches
// for it.
func (h *sshHost) vouched() []string {
	return []string{strings.TrimSpace(string(ssh.MarshalAuthorizedKey(h.hostKey.PublicKey())))}
}

// address is the next unused port of the peer, as the library names it.
func (h *sshHost) address() string {
	return netip.AddrPortFrom(h.ip, h.next).String()
}

// serve starts an SSH server on the next port and returns its address.
func (h *sshHost) serve(config *ssh.ServerConfig) string {
	h.t.Helper()
	return h.serveAs(config, h.hostKey)
}

// serveAs is serve with another host key.
func (h *sshHost) serveAs(config *ssh.ServerConfig, hostKey ssh.Signer) string {
	h.t.Helper()
	config.AddHostKey(hostKey)
	address := h.address()
	listener, err := h.server.Listen("tcp", fmt.Sprintf(":%d", h.next))
	if err != nil {
		h.t.Fatal(err)
	}
	h.next++
	h.t.Cleanup(func() { listener.Close() })
	go (&network.SSHServer{Config: config}).Serve(listener)
	return address
}

// sshClient is a connection of the library under test, closed when the test ends.
type sshClient struct {
	*sshConn
	stop func()
}

// connect makes a connection with the settings and the way to answer questions.
func (h *sshHost) connect(config sshConfig, ask func(question) (string, bool)) *sshClient {
	h.t.Helper()
	config.TimeoutMS = 6000
	conn, err := h.node.newSSH(config, ask)
	if err != nil {
		h.t.Fatal(err)
	}
	c := &sshClient{sshConn: conn, stop: sync.OnceFunc(conn.close)}
	h.t.Cleanup(c.stop)
	return c
}

// noQuestions is the answer to a login that must not ask anything.
func (h *sshHost) noQuestions(q question) (string, bool) {
	h.t.Errorf("unexpected question %+v", q)
	return "", false
}

// logIn logs in and fails the test when that does not work.
func (c *sshClient) logIn(t *testing.T) {
	t.Helper()
	if err := c.login(); err != nil {
		t.Fatalf("login failed with %s: %v", kindOf(err), err)
	}
}

// asked records the questions of a login and answers them.
type asked struct {
	mu        sync.Mutex
	questions []question
	// answer gives the reply to the n-th question, counting from 1.
	answer func(q question, n int) (string, bool)
}

// ask is the callback of a connection.
func (a *asked) ask(q question) (string, bool) {
	a.mu.Lock()
	a.questions = append(a.questions, q)
	n := len(a.questions)
	a.mu.Unlock()
	return a.answer(q, n)
}

// all is every question so far.
func (a *asked) all() []question {
	a.mu.Lock()
	defer a.mu.Unlock()
	return append([]question(nil), a.questions...)
}

// outcome is how a command ended.
type outcome struct {
	status int
	err    error
	out    string
	errOut string
}

// exec runs command with input on its standard input (none when nil) and
// collects what it wrote.
func (c *sshClient) exec(t *testing.T, command string, input io.Reader) outcome {
	t.Helper()
	outR, outW, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	errR, errW, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	var in *os.File
	if input != nil {
		inR, inW, err := os.Pipe()
		if err != nil {
			t.Fatal(err)
		}
		in = inR
		go func() {
			io.Copy(inW, input)
			inW.Close()
		}()
	}

	var o outcome
	var readers sync.WaitGroup
	collect := func(f *os.File, into *string) {
		defer readers.Done()
		data, _ := io.ReadAll(f)
		f.Close()
		*into = string(data)
	}
	readers.Add(2)
	go collect(outR, &o.out)
	go collect(errR, &o.errOut)

	done := make(chan struct{})
	go func() {
		o.status, o.err = c.run(command, in, outW, errW)
		close(done)
	}()
	select {
	case <-done:
	case <-time.After(patience):
		t.Fatalf("%q did not end", command)
	}
	readers.Wait()
	return o
}

// passwordConfig lets a user in with one password only.
func passwordConfig(password string) *ssh.ServerConfig {
	return &ssh.ServerConfig{
		PasswordCallback: func(conn ssh.ConnMetadata, given []byte) (*ssh.Permissions, error) {
			if string(given) == password {
				return &ssh.Permissions{}, nil
			}
			return nil, fmt.Errorf("wrong password")
		},
	}
}

// An SSH server that wants no authentication lets the user in and runs commands.
func TestSSHWithoutAuthentication(t *testing.T) {
	h := newSSHHost(t)
	address := h.serve(&ssh.ServerConfig{NoClientAuth: true})
	c := h.connect(sshConfig{Address: address, User: "me"}, h.noQuestions)
	c.logIn(t)

	o := c.exec(t, "echo hello", nil)
	if o.err != nil || o.status != 0 || o.out != "hello\n" {
		t.Fatalf("got status %d, output %q, error %v", o.status, o.out, o.err)
	}
}

// A key the server knows logs in without a question.
func TestSSHKey(t *testing.T) {
	h := newSSHHost(t)
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	block, err := ssh.MarshalPrivateKey(private, "")
	if err != nil {
		t.Fatal(err)
	}
	known, err := ssh.NewPublicKey(public)
	if err != nil {
		t.Fatal(err)
	}
	address := h.serve(&ssh.ServerConfig{
		PublicKeyCallback: func(conn ssh.ConnMetadata, key ssh.PublicKey) (*ssh.Permissions, error) {
			if conn.User() == "me" && bytes.Equal(key.Marshal(), known.Marshal()) {
				return &ssh.Permissions{}, nil
			}
			return nil, fmt.Errorf("unknown key")
		},
	})
	c := h.connect(sshConfig{Address: address, User: "me", Key: string(pem.EncodeToMemory(block))}, h.noQuestions)
	c.logIn(t)

	o := c.exec(t, "echo keyed", nil)
	if o.err != nil || o.status != 0 || o.out != "keyed\n" {
		t.Fatalf("got status %d, output %q, error %v", o.status, o.out, o.err)
	}
}

// A wrong password is asked again, with Retry set on the second question only.
func TestSSHPasswordOnSecondTry(t *testing.T) {
	h := newSSHHost(t)
	address := h.serve(passwordConfig("secret"))
	a := &asked{answer: func(q question, n int) (string, bool) {
		if n == 1 {
			return "wrong", true
		}
		return "secret", true
	}}
	c := h.connect(sshConfig{Address: address, User: "me"}, a.ask)
	c.logIn(t)

	questions := a.all()
	if len(questions) != 2 {
		t.Fatalf("asked %d questions, want 2: %+v", len(questions), questions)
	}
	for i, q := range questions {
		if q.Kind != "password" || q.User != "me" || q.Retry != (i == 1) {
			t.Fatalf("question %d is %+v", i+1, q)
		}
	}
	if o := c.exec(t, "true", nil); o.err != nil || o.status != 0 {
		t.Fatalf("got status %d, error %v", o.status, o.err)
	}
}

// A server that asks for a code or a password by keyboard-interactive gets the
// answer, and the library says which kind of question it was.
func TestSSHKeyboardInteractive(t *testing.T) {
	h := newSSHHost(t)
	for _, tc := range []struct {
		name   string
		prompt string
		echo   bool
		want   question
	}{
		{"code", "Verification code:", true, question{Kind: "prompt", Text: "Verification code:", Echo: true}},
		{"password", "Password: ", false, question{Kind: "password", User: "me"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h.t = t
			address := h.serve(&ssh.ServerConfig{
				KeyboardInteractiveCallback: func(conn ssh.ConnMetadata, client ssh.KeyboardInteractiveChallenge) (*ssh.Permissions, error) {
					answers, err := client(conn.User(), "", []string{tc.prompt}, []bool{tc.echo})
					if err != nil {
						return nil, err
					}
					if len(answers) == 1 && answers[0] == "123456" {
						return &ssh.Permissions{}, nil
					}
					return nil, fmt.Errorf("wrong answer")
				},
			})
			a := &asked{answer: func(question, int) (string, bool) { return "123456", true }}
			c := h.connect(sshConfig{Address: address, User: "me"}, a.ask)
			c.logIn(t)

			questions := a.all()
			if len(questions) != 1 {
				t.Fatalf("asked %+v, want just %+v", questions, tc.want)
			}
			got := questions[0]
			if got.Kind != tc.want.Kind || got.User != tc.want.User && tc.want.Kind == "password" ||
				tc.want.Kind == "prompt" && (got.Text != tc.want.Text || got.Echo != tc.want.Echo) {
				t.Fatalf("asked %+v, want %+v", got, tc.want)
			}
		})
	}
}

// Nothing listening on the port is refused.
func TestSSHRefused(t *testing.T) {
	h := newSSHHost(t)
	c := h.connect(sshConfig{Address: h.address(), User: "me"}, h.noQuestions)

	err := c.login()
	if got := kindOf(err); got != "refused" {
		t.Fatalf("error kind %s, want refused", got)
	}
}

// A login that the user gives up, or that keeps failing, is denied.
func TestSSHDenied(t *testing.T) {
	h := newSSHHost(t)

	t.Run("given up", func(t *testing.T) {
		h.t = t
		address := h.serve(passwordConfig("secret"))
		c := h.connect(sshConfig{Address: address, User: "me"}, func(question) (string, bool) { return "", false })
		if got := kindOf(c.login()); got != "denied" {
			t.Fatalf("error kind %s, want denied", got)
		}
	})

	t.Run("wrong credentials", func(t *testing.T) {
		h.t = t
		address := h.serve(passwordConfig("secret"))
		a := &asked{answer: func(question, int) (string, bool) { return "wrong", true }}
		c := h.connect(sshConfig{Address: address, User: "me"}, a.ask)
		if got := kindOf(c.login()); got != "denied" {
			t.Fatalf("error kind %s, want denied", got)
		}
		if n := len(a.all()); n < 1 || n > 3 {
			t.Fatalf("asked %d times, want between 1 and 3", n)
		}
	})
}

// A check-mode banner's link is reported once, and the login completes when
// the server lets the user in afterwards. Other banners are not reported, and
// neither is a link that is not the control server's. This holds for a
// computer whose host key the tailnet vouches for.
func TestSSHCheckBanner(t *testing.T) {
	h := newSSHHost(t)
	checkURL := h.node.cfg.Control + "/a/abc123def456"

	t.Run("confirmation", func(t *testing.T) {
		h.t = t
		release := make(chan struct{})
		open := sync.OnceFunc(func() { close(release) })
		t.Cleanup(open)
		address := h.serve(&ssh.ServerConfig{
			NoClientAuth: true,
			NoClientAuthCallback: func(conn ssh.ConnMetadata) (*ssh.Permissions, error) {
				conn.(interface{ SendAuthBanner(string) error }).SendAuthBanner(checkBanner(checkURL))
				<-release
				return &ssh.Permissions{}, nil
			},
		})
		browsed := make(chan string, 4)
		c := h.connect(sshConfig{Address: address, User: "me", HostKeys: h.vouched()}, func(q question) (string, bool) {
			if q.Kind != "browse" {
				t.Errorf("unexpected question %+v", q)
				return "", false
			}
			browsed <- q.URL
			return "", true
		})
		done := make(chan error, 1)
		go func() { done <- c.login() }()

		select {
		case url := <-browsed:
			if url != checkURL {
				t.Fatalf("reported %q, want %q", url, checkURL)
			}
		case err := <-done:
			t.Fatalf("login ended without reporting the link: %v", err)
		case <-time.After(patience):
			t.Fatal("the link was never reported")
		}
		select {
		case err := <-done:
			t.Fatalf("login ended before the confirmation: %v", err)
		case <-time.After(300 * time.Millisecond):
		}

		open()
		select {
		case err := <-done:
			if err != nil {
				t.Fatalf("login failed with %s: %v", kindOf(err), err)
			}
		case <-time.After(patience):
			t.Fatal("login did not complete after the confirmation")
		}
		if len(browsed) != 0 {
			t.Fatal("the link was reported more than once")
		}
	})

	for name, banner := range map[string]string{
		"other banner":        "Welcome to spark\r\n",
		"another site's link": checkBanner("https://login.example.com/a/abc123def456"),
		"a lookalike link":    checkBanner(h.node.cfg.Control + ".example.com/a/abc123def456"),
	} {
		t.Run(name, func(t *testing.T) {
			h.t = t
			address := h.serve(&ssh.ServerConfig{
				NoClientAuth:   true,
				BannerCallback: func(ssh.ConnMetadata) string { return banner },
			})
			c := h.connect(sshConfig{Address: address, User: "me", HostKeys: h.vouched()}, h.noQuestions)
			c.logIn(t)
		})
	}
}

// A computer whose host key the tailnet does not vouch for cannot send the
// person to a page: even the control server's own page is only text there.
func TestSSHBannerWithoutVouchedKeys(t *testing.T) {
	h := newSSHHost(t)
	checkURL := h.node.cfg.Control + "/a/abc123def456"
	address := h.serve(&ssh.ServerConfig{
		NoClientAuth:   true,
		BannerCallback: func(ssh.ConnMetadata) string { return checkBanner(checkURL) },
	})
	c := h.connect(sshConfig{Address: address, User: "me"}, h.noQuestions)
	c.logIn(t)
}

// A message of a computer is kept as text no longer than saidMax, without
// control or direction characters, to say why a login failed.
func TestSSHBannerIsBounded(t *testing.T) {
	h := newSSHHost(t)
	long := "\x1b[2J\u202e" + strings.Repeat("x", 3*saidMax)
	address := h.serve(&ssh.ServerConfig{
		BannerCallback: func(ssh.ConnMetadata) string { return long },
		PasswordCallback: func(ssh.ConnMetadata, []byte) (*ssh.Permissions, error) {
			return nil, fmt.Errorf("no")
		},
	})
	c := h.connect(sshConfig{Address: address, User: "me"}, func(question) (string, bool) { return "wrong", true })
	err := c.login()
	if got := kindOf(err); got != "denied" {
		t.Fatalf("error kind %s, want denied", got)
	}
	_, said, found := strings.Cut(err.Error(), "the computer said: ")
	if !found {
		t.Fatalf("the failure does not say what the computer said: %v", err)
	}
	said = strings.TrimSuffix(said, ")")
	if n := len([]rune(said)); n != saidMax {
		t.Fatalf("kept %d characters, want %d", n, saidMax)
	}
	if strings.ContainsAny(said, "\x1b\u202e") {
		t.Fatalf("control characters survived: %q", said)
	}
}

// A computer that asks to confirm on a second, different page fails the login;
// the same page again is no second page.
func TestSSHTwoPages(t *testing.T) {
	h := newSSHHost(t)
	first := h.node.cfg.Control + "/a/abc123def456"
	second := h.node.cfg.Control + "/a/ffffffffffff"

	for _, tc := range []struct {
		name    string
		banners []string
		want    string
	}{
		{"the same page twice", []string{checkBanner(first), checkBanner(first)}, ""},
		{"two pages", []string{checkBanner(first), checkBanner(second)}, "denied"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h.t = t
			address := h.serve(&ssh.ServerConfig{
				NoClientAuth: true,
				NoClientAuthCallback: func(conn ssh.ConnMetadata) (*ssh.Permissions, error) {
					send := conn.(interface{ SendAuthBanner(string) error })
					for _, banner := range tc.banners {
						send.SendAuthBanner(banner)
					}
					return &ssh.Permissions{}, nil
				},
			})
			var mu sync.Mutex
			var pages []string
			c := h.connect(sshConfig{Address: address, User: "me", HostKeys: h.vouched()}, func(q question) (string, bool) {
				mu.Lock()
				defer mu.Unlock()
				pages = append(pages, q.URL)
				return "", true
			})
			err := c.login()
			if tc.want == "" && err != nil {
				t.Fatalf("login failed with %s: %v", kindOf(err), err)
			}
			if tc.want != "" && kindOf(err) != tc.want {
				t.Fatalf("error kind %s, want %s", kindOf(err), tc.want)
			}
			mu.Lock()
			defer mu.Unlock()
			if len(pages) != 1 || pages[0] != first {
				t.Fatalf("the person was sent to %q, want just %q", pages, first)
			}
		})
	}
}

// A connection is made only to a current peer of the tailnet, through the
// node's own stack: a listener on the device's own network is never reached,
// whatever its address, and neither is a tailnet address nobody has.
func TestSSHReachesOnlyPeers(t *testing.T) {
	h := newSSHHost(t)
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { listener.Close() })
	var accepted atomic.Int32
	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			accepted.Add(1)
			conn.Close()
		}
	}()

	for name, address := range map[string]string{
		"the device's own network":     listener.Addr().String(),
		"a tailnet address nobody has": netip.AddrPortFrom(netip.MustParseAddr("100.64.255.254"), 22).String(),
	} {
		t.Run(name, func(t *testing.T) {
			h.t = t
			c := h.connect(sshConfig{Address: address, User: "me"}, h.noQuestions)
			if got := kindOf(c.login()); got != "unreachable" {
				t.Fatalf("error kind %s, want unreachable", got)
			}
		})
	}
	if n := accepted.Load(); n != 0 {
		t.Fatalf("the device's own network was connected to %d times", n)
	}
}

// A peer that left the tailnet is no longer reached, though it still listens.
func TestSSHPeerThatLeft(t *testing.T) {
	h := newSSHHost(t)
	address := h.serve(&ssh.ServerConfig{NoClientAuth: true})
	h.connect(sshConfig{Address: address, User: "me"}, h.noQuestions).logIn(t)

	self := h.node.watch.await(t, "the node running", isUp).Status.Self
	if err := h.network.Remove(self.PublicKey, h.server); err != nil {
		t.Fatal(err)
	}
	h.node.watch.await(t, "spark gone", func(s reported) bool { return isUp(s) && !hasPeer(s, "spark") })

	c := h.connect(sshConfig{Address: address, User: "me"}, h.noQuestions)
	if got := kindOf(c.login()); got != "unreachable" {
		t.Fatalf("error kind %s, want unreachable", got)
	}
}

// Only a prompt that plainly asks for the account's password is answered as
// one; any other hidden prompt is put to the person as itself, and what was
// typed for the password is never given to it.
func TestSSHPromptKinds(t *testing.T) {
	for prompt, want := range map[string]bool{
		"Password:":                  true,
		"Password":                   true,
		"password: ":                 true,
		"me@spark's password:":       true,
		"Password for me@spark:":     true,
		"One-time password:":         false,
		"OTP:":                       false,
		"Verification code:":         false,
		"Enter passcode:":            false,
		"Token:":                     false,
		"New password:":              false,
		"Retype new password:":       false,
		"Password (verification):":   false,
		"Current password and code:": false,
	} {
		if got := accountPassword(prompt); got != want {
			t.Errorf("accountPassword(%q) = %v, want %v", prompt, got, want)
		}
	}

	h := newSSHHost(t)
	address := h.serve(&ssh.ServerConfig{
		KeyboardInteractiveCallback: func(conn ssh.ConnMetadata, client ssh.KeyboardInteractiveChallenge) (*ssh.Permissions, error) {
			first, err := client(conn.User(), "", []string{"Password: "}, []bool{false})
			if err != nil || len(first) != 1 || first[0] != "secret" {
				return nil, fmt.Errorf("wrong password")
			}
			second, err := client(conn.User(), "", []string{"One-time password: "}, []bool{false})
			if err != nil || len(second) != 1 || second[0] != "123456" {
				return nil, fmt.Errorf("wrong code")
			}
			return &ssh.Permissions{}, nil
		},
	})
	a := &asked{answer: func(q question, _ int) (string, bool) {
		if q.Kind == "password" {
			return "secret", true
		}
		return "123456", true
	}}
	c := h.connect(sshConfig{Address: address, User: "me"}, a.ask)
	c.logIn(t)

	questions := a.all()
	if len(questions) != 2 || questions[0].Kind != "password" || questions[1].Kind != "prompt" ||
		questions[1].Text != "One-time password: " || questions[1].Echo {
		t.Fatalf("asked %+v, want a password, then the server's own prompt", questions)
	}
}

// A command's exit status, a signal that ended it, its streams and its input
// come through exactly.
func TestSSHCommands(t *testing.T) {
	h := newSSHHost(t)
	address := h.serve(&ssh.ServerConfig{NoClientAuth: true})
	c := h.connect(sshConfig{Address: address, User: "me"}, h.noQuestions)
	c.logIn(t)

	for _, tc := range []struct {
		command string
		status  int
	}{
		{"true", 0},
		{"exit 3", 3},
		{"kill -KILL $$", 255},
	} {
		o := c.exec(t, tc.command, nil)
		if o.err != nil || o.status != tc.status {
			t.Errorf("%q: status %d, error %v; want status %d", tc.command, o.status, o.err, tc.status)
		}
	}

	o := c.exec(t, "echo out; echo err >&2; exit 4", nil)
	if o.err != nil || o.status != 4 || o.out != "out\n" || o.errOut != "err\n" {
		t.Errorf("streams: status %d, stdout %q, stderr %q, error %v", o.status, o.out, o.errOut, o.err)
	}

	o = c.exec(t, "cat", strings.NewReader("some input\nmore"))
	if o.err != nil || o.status != 0 || o.out != "some input\nmore" {
		t.Errorf("input: status %d, stdout %q, error %v", o.status, o.out, o.err)
	}
}

// More input than the channel's window holds does not stall a command that
// ends without reading it.
func TestSSHInputBeyondWindow(t *testing.T) {
	h := newSSHHost(t)
	address := h.serve(&ssh.ServerConfig{NoClientAuth: true})
	c := h.connect(sshConfig{Address: address, User: "me"}, h.noQuestions)
	c.logIn(t)

	o := c.exec(t, "echo early", bytes.NewReader(make([]byte, 16<<20)))
	if o.err != nil || o.status != 0 || o.out != "early\n" {
		t.Fatalf("got status %d, output %q, error %v", o.status, o.out, o.err)
	}
}

// Closing a connection while its login waits for an answer ends the login as closed.
func TestSSHCloseDuringLogin(t *testing.T) {
	h := newSSHHost(t)
	address := h.serve(passwordConfig("secret"))
	waiting := make(chan struct{})
	release := make(chan struct{})
	var once sync.Once
	c := h.connect(sshConfig{Address: address, User: "me"}, func(question) (string, bool) {
		once.Do(func() { close(waiting) })
		<-release
		return "", false
	})
	done := make(chan error, 1)
	go func() { done <- c.login() }()
	select {
	case <-waiting:
	case <-time.After(patience):
		t.Fatal("the login never asked")
	}

	closed := make(chan struct{})
	go func() {
		c.stop()
		close(closed)
	}()
	time.Sleep(200 * time.Millisecond)
	close(release)

	select {
	case err := <-done:
		if got := kindOf(err); got != "closed" {
			t.Fatalf("login ended with %s, want closed", got)
		}
	case <-time.After(patience):
		t.Fatal("login did not end")
	}
	select {
	case <-closed:
	case <-time.After(patience):
		t.Fatal("close did not return")
	}
}

// Closing a connection while a command runs ends the run as closed.
func TestSSHCloseDuringRun(t *testing.T) {
	h := newSSHHost(t)
	address := h.serve(&ssh.ServerConfig{NoClientAuth: true})
	c := h.connect(sshConfig{Address: address, User: "me"}, h.noQuestions)
	c.logIn(t)

	result := make(chan outcome, 1)
	go func() { result <- c.exec(t, "exec sleep 30", nil) }()
	time.Sleep(500 * time.Millisecond)
	c.stop()

	select {
	case o := <-result:
		if got := kindOf(o.err); got != "closed" {
			t.Fatalf("run ended with %s (status %d), want closed", got, o.status)
		}
	case <-time.After(patience):
		t.Fatal("run did not end")
	}
}

// Host keys the tailnet vouches for must include the server's; with none
// listed, any is taken.
func TestSSHHostKey(t *testing.T) {
	h := newSSHHost(t)
	other, err := network.NewHostKey()
	if err != nil {
		t.Fatal(err)
	}
	line := func(key ssh.PublicKey) string { return strings.TrimSpace(string(ssh.MarshalAuthorizedKey(key))) }
	ours, theirs := line(h.hostKey.PublicKey()), line(other.PublicKey())

	for _, tc := range []struct {
		name string
		keys []string
		want string
	}{
		{"listed", []string{ours}, ""},
		{"listed among others", []string{theirs, ours}, ""},
		{"none listed", nil, ""},
		{"mismatch", []string{theirs}, "host_key"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h.t = t
			address := h.serve(&ssh.ServerConfig{NoClientAuth: true})
			c := h.connect(sshConfig{Address: address, User: "me", HostKeys: tc.keys}, h.noQuestions)
			err := c.login()
			if tc.want == "" && err != nil {
				t.Fatalf("login failed with %s: %v", kindOf(err), err)
			}
			if tc.want != "" && kindOf(err) != tc.want {
				t.Fatalf("error kind %s, want %s", kindOf(err), tc.want)
			}
		})
	}
}
