package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/netip"
	"os"
	"regexp"
	"slices"
	"strings"
	"sync"
	"time"
	"unicode"

	"golang.org/x/crypto/ssh"
)

const (
	// defaultReach is how long reaching a host may take when the config says
	// nothing.
	defaultReach = 15 * time.Second
	// keepInterval is how often an idle connection asks the host whether it is
	// there.
	keepInterval = 15 * time.Second
	// keepWait is how long the host has to answer such a question. A host that
	// did not is gone: with the interval, a dead peer is noticed within 30 s.
	keepWait = 15 * time.Second
	// maxAsks is how many times a login asks the person for a password or an
	// answer before it gives up: three tries in all.
	maxAsks = 3
	// maxAttempts bounds the authentication attempts of one login, whatever
	// the host keeps offering.
	maxAttempts = 8
)

// methodKeyboard and methodPassword are the names RFC 4252 gives the methods
// that take what a person types.
const (
	methodKeyboard = "keyboard-interactive"
	methodPassword = "password"
	methodKey      = "publickey"
)

// sshConfig is what an SSH connection is made with.
type sshConfig struct {
	// Address is the host and port to connect to, over the tailnet.
	Address string `json:"address"`
	// User is the account to log in to.
	User string `json:"user"`
	// Key is an OpenSSH PEM private key, or empty.
	Key string `json:"key"`
	// HostKeys are the host keys, as authorized_keys lines, the tailnet vouches
	// for; empty means any host key is taken, because the tailnet already
	// proved which machine the address is.
	HostKeys []string `json:"host_keys"`
	// TimeoutMS bounds reaching the host, in milliseconds; it does not bound
	// a person answering.
	TimeoutMS int `json:"timeout_ms"`
}

// question is what a login asks the person.
type question struct {
	// Kind is `password`, `prompt` or `browse`.
	Kind string
	// User is the account a password is asked for.
	User string
	// Text is the host's own prompt.
	Text string
	// URL is the link a check wants visited.
	URL string
	// Retry tells that a password was asked before and did not work.
	Retry bool
	// Echo tells that what is typed may be shown.
	Echo bool
}

// MarshalJSON writes the fields that belong to the question's kind, as the
// C interface describes them.
func (q question) MarshalJSON() ([]byte, error) {
	switch q.Kind {
	case "password":
		return json.Marshal(struct {
			Kind  string `json:"kind"`
			User  string `json:"user"`
			Retry bool   `json:"retry"`
		}{q.Kind, q.User, q.Retry})
	case "prompt":
		return json.Marshal(struct {
			Kind string `json:"kind"`
			Text string `json:"text"`
			Echo bool   `json:"echo"`
		}{q.Kind, q.Text, q.Echo})
	default:
		return json.Marshal(struct {
			Kind string `json:"kind"`
			URL  string `json:"url"`
		}{q.Kind, q.URL})
	}
}

// sshConn is one SSH connection over the tailnet: logged in once, then used
// for any number of commands at the same time.
type sshConn struct {
	// n is the node the connection goes through.
	n *node
	// cfg is what the connection was made with.
	cfg sshConfig
	// target is the address of the host, which must be a current peer of the
	// node's tailnet when the connection is made.
	target netip.AddrPort
	// signer is the private key, if one was given.
	signer ssh.Signer
	// hostKeys are the keys the tailnet vouches for.
	hostKeys []ssh.PublicKey
	// reach is how long reaching the host may take.
	reach time.Duration
	// ask puts a question to the person.
	ask func(question) (string, bool)

	// ctx ends when the connection is closed.
	ctx    context.Context
	cancel context.CancelFunc
	// loginMu makes the logins one at a time.
	loginMu sync.Mutex

	// mu guards what follows.
	mu sync.Mutex
	// cond is signalled when `asking` drops.
	cond *sync.Cond
	// closed is set when the connection was closed.
	closed bool
	// asking counts the questions being asked.
	asking int
	// conn is the network connection, from the moment it exists.
	conn net.Conn
	// client is the logged-in SSH client.
	client *ssh.Client
	// lost is why the host was given up on, when it was.
	lost error
	// runs are the commands running.
	runs map[*running]struct{}
}

// running is the descriptors of one command, closed once when it ends or the
// connection does.
type running struct {
	files []*os.File
	once  sync.Once
}

// release closes the descriptors. Closing a file that something is blocked on
// ends that.
func (r *running) release() {
	r.once.Do(func() {
		for _, file := range r.files {
			if file != nil {
				file.Close()
			}
		}
	})
}

// newSSH prepares a connection through the node. Nothing goes over the network
// before `login`.
func (n *node) newSSH(cfg sshConfig, ask func(question) (answer string, ok bool)) (*sshConn, error) {
	target, err := netip.ParseAddrPort(cfg.Address)
	if err != nil {
		return nil, newKindError(kindFailed, "%q is not a tailnet address and port", cfg.Address)
	}
	if cfg.User == "" {
		return nil, newKindError(kindFailed, "an SSH login needs a user name")
	}
	target = netip.AddrPortFrom(target.Addr().Unmap(), target.Port())
	c := &sshConn{n: n, cfg: cfg, target: target, ask: ask, runs: make(map[*running]struct{})}
	c.cond = sync.NewCond(&c.mu)
	c.reach = defaultReach
	if cfg.TimeoutMS > 0 {
		c.reach = time.Duration(cfg.TimeoutMS) * time.Millisecond
	}
	if cfg.Key != "" {
		signer, err := ssh.ParsePrivateKey([]byte(cfg.Key))
		var missing *ssh.PassphraseMissingError
		switch {
		case errors.As(err, &missing):
			return nil, newKindError(kindFailed, "the private key is protected by a passphrase")
		case err != nil:
			return nil, newKindError(kindFailed, "the private key can't be read: %v", err)
		}
		c.signer = signer
	}
	for _, line := range cfg.HostKeys {
		key, _, _, _, err := ssh.ParseAuthorizedKey([]byte(line))
		if err != nil {
			return nil, newKindError(kindFailed, "a host key can't be read: %v", err)
		}
		c.hostKeys = append(c.hostKeys, key)
	}
	c.ctx, c.cancel = context.WithCancel(context.Background())
	if err := n.addConn(c); err != nil {
		c.cancel()
		return nil, err
	}
	return c, nil
}

// isClosed reports whether the connection was closed.
func (c *sshConn) isClosed() bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.closed
}

// login reaches the host and logs in, asking the person what it must. It
// blocks until it is done, and returns at once when the connection is logged
// in already.
func (c *sshConn) login() error {
	c.loginMu.Lock()
	defer c.loginMu.Unlock()
	c.mu.Lock()
	closed, done := c.closed, c.client != nil
	c.mu.Unlock()
	if closed {
		return closedError("the SSH connection")
	}
	if done {
		return nil
	}

	start := time.Now()
	dialing, stop := context.WithDeadline(c.ctx, start.Add(c.reach))
	defer stop()
	conn, err := c.n.dialPeer(dialing, c.target)
	if err != nil {
		return c.dialFailure(err)
	}
	c.mu.Lock()
	if c.closed {
		c.mu.Unlock()
		conn.Close()
		return closedError("the SSH connection")
	}
	c.conn = conn
	c.mu.Unlock()

	flow := &authFlow{c: c, conn: conn, offered: make(map[string]bool)}
	conn.SetDeadline(start.Add(c.reach))
	clientConfig := &ssh.ClientConfig{
		User:              c.cfg.User,
		AuthCallback:      flow.next,
		HostKeyCallback:   flow.hostKey,
		BannerCallback:    flow.banner,
		HostKeyAlgorithms: c.hostKeyAlgorithms(),
	}
	sshc, channels, requests, err := ssh.NewClientConn(conn, c.cfg.Address, clientConfig)
	if err != nil {
		conn.Close()
		return c.handshakeFailure(err, flow)
	}
	conn.SetDeadline(time.Time{})
	client := ssh.NewClient(sshc, channels, requests)
	c.mu.Lock()
	if c.closed {
		c.mu.Unlock()
		client.Close()
		return closedError("the SSH connection")
	}
	c.client = client
	c.mu.Unlock()
	go c.keepAlive(client)
	return nil
}

// dialFailure turns the failure of reaching the host into the C interface's.
func (c *sshConn) dialFailure(err error) error {
	address := c.cfg.Address
	text := strings.ToLower(err.Error())
	var kind *kindError
	switch {
	case c.isClosed() || errors.Is(err, context.Canceled):
		return closedError("the SSH connection")
	case errors.As(err, &kind):
		return kind
	case isTimeout(err):
		return newKindError(kindUnreachable, "no answer from %s within %s", address, c.reach.Round(time.Second))
	case strings.Contains(text, "refused"):
		return newKindError(kindRefused, "nothing listens on %s: the connection was refused", address)
	case strings.Contains(text, "backend in state"):
		return newKindError(kindNotRunning, "the node is not running: %v", err)
	default:
		return newKindError(kindUnreachable, "%s can't be reached: %v", address, err)
	}
}

// handshakeFailure turns the failure of the SSH handshake or login into the C
// interface's. What the host said in a banner, when it said anything, tells why.
func (c *sshConn) handshakeFailure(err error, flow *authFlow) error {
	address := c.cfg.Address
	var kind *kindError
	switch {
	case c.isClosed():
		return closedError("the SSH connection")
	case flow.hostKeyErr != nil:
		return flow.hostKeyErr
	case flow.pageErr != nil:
		return flow.pageErr
	case flow.gaveUp:
		return newKindError(kindDenied, "the login to %s was given up", address)
	case errors.As(err, &kind):
		return flow.withBanner(kind)
	case isTimeout(err):
		return newKindError(kindUnreachable, "no answer from %s within %s", address, c.reach.Round(time.Second))
	case strings.Contains(err.Error(), "unable to authenticate"):
		return flow.withBanner(newKindError(kindDenied, "%s did not let %s in", address, c.cfg.User))
	default:
		return flow.withBanner(newKindError(kindFailed, "the SSH login to %s failed: %v", address, err))
	}
}

// hostKeyAlgorithms returns the host key algorithms to ask the host for: those
// of the keys the tailnet vouches for, or nil for the library's own choice when
// it vouches for none.
func (c *sshConn) hostKeyAlgorithms() []string {
	var algorithms []string
	for _, key := range c.hostKeys {
		var these []string
		if key.Type() == ssh.KeyAlgoRSA {
			these = []string{ssh.KeyAlgoRSASHA512, ssh.KeyAlgoRSASHA256, ssh.KeyAlgoRSA}
		} else {
			these = []string{key.Type()}
		}
		for _, algorithm := range these {
			if !slices.Contains(algorithms, algorithm) {
				algorithms = append(algorithms, algorithm)
			}
		}
	}
	return algorithms
}

// keepAlive asks the host every keepInterval whether it is there; a host that
// does not answer within keepWait is given up on, which ends the connection
// and every command on it.
func (c *sshConn) keepAlive(client *ssh.Client) {
	defer recoverLog("ssh keepalive")
	gone := make(chan struct{})
	go func() {
		defer recoverLog("ssh wait")
		client.Wait()
		close(gone)
	}()
	ticker := time.NewTicker(keepInterval)
	defer ticker.Stop()
	for {
		select {
		case <-c.ctx.Done():
			return
		case <-gone:
			return
		case <-ticker.C:
		}
		answered := make(chan struct{})
		go func() {
			defer recoverLog("ssh keepalive request")
			client.SendRequest("keepalive@openssh.com", true, nil)
			close(answered)
		}()
		select {
		case <-answered:
		case <-c.ctx.Done():
			return
		case <-gone:
			return
		case <-time.After(keepWait):
			c.mu.Lock()
			c.lost = newKindError(kindUnreachable, "%s stopped answering: the connection was lost", c.cfg.Address)
			c.mu.Unlock()
			client.Close()
			return
		}
	}
}

// lostError returns why the host was given up on, or nil.
func (c *sshConn) lostError() error {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.lost
}

// run runs `command` on the host, without a terminal, and waits for it to
// end. `in`, `out` and `errOut` become the command's input, output and error
// output; any may be nil (no input, output dropped). They are closed before it
// returns, whatever happens. The status is the command's exit status, 255 when
// a signal ended it.
func (c *sshConn) run(command string, in, out, errOut *os.File) (status int, err error) {
	files := &running{files: []*os.File{in, out, errOut}}
	defer files.release()

	c.mu.Lock()
	client := c.client
	switch {
	case c.closed:
		c.mu.Unlock()
		return -1, closedError("the SSH connection")
	case client == nil:
		c.mu.Unlock()
		return -1, newKindError(kindFailed, "the SSH login to %s has not finished", c.cfg.Address)
	}
	c.runs[files] = struct{}{}
	c.mu.Unlock()
	defer func() {
		c.mu.Lock()
		delete(c.runs, files)
		c.mu.Unlock()
	}()

	session, err := client.NewSession()
	if err != nil {
		return -1, c.sessionFailure("opening a session", err)
	}
	defer session.Close()
	stdout, err := session.StdoutPipe()
	if err != nil {
		return -1, c.sessionFailure("opening a session", err)
	}
	stderr, err := session.StderrPipe()
	if err != nil {
		return -1, c.sessionFailure("opening a session", err)
	}
	var stdin io.WriteCloser
	if in != nil {
		if stdin, err = session.StdinPipe(); err != nil {
			return -1, c.sessionFailure("opening a session", err)
		}
	}
	if err := session.Start(command); err != nil {
		return -1, c.sessionFailure("starting the command", err)
	}

	var outputs, feeding sync.WaitGroup
	outputs.Add(2)
	go drain(&outputs, out, stdout)
	go drain(&outputs, errOut, stderr)
	if stdin != nil {
		feeding.Add(1)
		go func() {
			defer feeding.Done()
			defer recoverLog("ssh input")
			io.Copy(stdin, in)
			stdin.Close()
		}()
	}

	ended := session.Wait()
	// The command is over: what was still to be written to it never will be,
	// and the writer may be blocked on the descriptor it reads from.
	if in != nil {
		in.Close()
	}
	outputs.Wait()
	feeding.Wait()
	return c.exitStatus(ended)
}

// drain copies the command's output into `to` until it ends, and keeps reading
// (and dropping) when `to` fails or is nil, so that the command is not held up.
func drain(done *sync.WaitGroup, to *os.File, from io.Reader) {
	defer done.Done()
	defer recoverLog("ssh output")
	if to != nil {
		if _, err := io.Copy(to, from); err == nil {
			return
		}
	}
	io.Copy(io.Discard, from)
}

// exitStatus turns how a command ended into its status.
func (c *sshConn) exitStatus(ended error) (int, error) {
	if ended == nil {
		return 0, nil
	}
	var exit *ssh.ExitError
	if errors.As(ended, &exit) {
		code := exit.ExitStatus()
		if exit.Signal() != "" || code < 0 || code > 255 {
			code = 255
		}
		return code, nil
	}
	return -1, c.sessionFailure("running the command", ended)
}

// sessionFailure turns a failure of a session into the C interface's.
func (c *sshConn) sessionFailure(what string, err error) error {
	if c.isClosed() {
		return closedError("the SSH connection")
	}
	if lost := c.lostError(); lost != nil {
		return lost
	}
	var missing *ssh.ExitMissingError
	if errors.As(err, &missing) || errors.Is(err, io.EOF) {
		return newKindError(kindUnreachable, "%s ended the connection while %s", c.cfg.Address, what)
	}
	return newKindError(kindFailed, "%s on %s failed: %v", what, c.cfg.Address, err)
}

// close ends the connection from any thread, in any state: a login or a
// command in progress returns `closed`. It returns once no question is being
// asked any more; the caller must have made a question that waits for the
// person return first.
func (c *sshConn) close() {
	c.mu.Lock()
	first := !c.closed
	c.closed = true
	conn, client := c.conn, c.client
	runs := make([]*running, 0, len(c.runs))
	for r := range c.runs {
		runs = append(runs, r)
	}
	c.mu.Unlock()

	if first {
		c.cancel()
		if client != nil {
			client.Close()
		}
		if conn != nil {
			conn.Close()
		}
		for _, r := range runs {
			r.release()
		}
		c.n.forgetConn(c)
	}

	c.mu.Lock()
	for c.asking > 0 {
		c.cond.Wait()
	}
	c.mu.Unlock()
}

// errGaveUp is what a question the person did not answer fails the method with.
var errGaveUp = errors.New("the login was given up")

// errTries is what a method fails with when the person was asked as often as a
// login may ask: the computer took none of the answers.
var errTries error = newKindError(kindDenied, "the person was asked three times")

// authFlow is the state of one login: what it has asked, which password was
// offered to whom, and what the host said on the way.
type authFlow struct {
	// c is the connection that logs in.
	c *sshConn
	// conn is the network connection, whose deadline bounds reaching the host.
	conn net.Conn

	// keyTried tells that the private key was offered.
	keyTried bool
	// attempts counts the authentication attempts.
	attempts int
	// asks counts the rounds that asked the person for a password or an answer.
	asks int
	// passwords counts the passwords asked.
	passwords int
	// hasCurrent tells that `current` holds a password; current is the one
	// typed last, and offered says which methods were given it.
	hasCurrent bool
	current    string
	offered    map[string]bool
	// gaveUp is set when the person declined a question.
	gaveUp bool
	// hostKeyErr is the failure of a host key that is not vouched for.
	hostKeyErr error
	// page is the page the person was sent to confirm the login on, and
	// pageErr the failure of a host that asked for another.
	page    string
	pageErr error
	// said is the last message of the host that was not a check page.
	said string
}

// next picks the method of the next attempt (the host was already asked for
// none). The order is the key, then keyboard-interactive and password, each
// offered the password the other was given before the person is asked again;
// three questions in all.
func (a *authFlow) next(ctx *ssh.ClientAuthContext) (ssh.AuthMethod, error) {
	if a.c.isClosed() {
		return nil, closedError("the SSH connection")
	}
	if a.gaveUp {
		return nil, errGaveUp
	}
	a.attempts++
	if a.attempts > maxAttempts {
		return nil, newKindError(kindDenied, "%s did not let %s in", a.c.cfg.Address, a.c.cfg.User)
	}
	allowed := func(method string) bool { return slices.Contains(ctx.AllowedMethods, method) }
	if a.c.signer != nil && !a.keyTried && allowed(methodKey) {
		a.keyTried = true
		return ssh.PublicKeys(a.c.signer), nil
	}
	typed := []string{methodKeyboard, methodPassword}
	if a.hasCurrent {
		for _, method := range typed {
			if allowed(method) && !a.offered[method] {
				return a.method(method), nil
			}
		}
	}
	if a.asks < maxAsks {
		for _, method := range typed {
			if allowed(method) {
				return a.method(method), nil
			}
		}
	}
	return nil, newKindError(kindDenied, "%s did not let %s in", a.c.cfg.Address, a.c.cfg.User)
}

// method returns the authentication method of that name.
func (a *authFlow) method(name string) ssh.AuthMethod {
	if name == methodKeyboard {
		return ssh.KeyboardInteractive(a.challenge)
	}
	return ssh.PasswordCallback(a.password)
}

// password answers the password method: the password the other method was
// given when this one was not offered it yet, else one the person types.
func (a *authFlow) password() (string, error) {
	counted := false
	return a.takePassword(methodPassword, &counted)
}

// challenge answers the keyboard-interactive method. A question that asks for
// a password is handled as the password method's; any other is put to the
// person as it is.
func (a *authFlow) challenge(_, _ string, questions []string, echoes []bool) ([]string, error) {
	answers := make([]string, len(questions))
	counted := false
	for i, text := range questions {
		echo := i < len(echoes) && echoes[i]
		if !echo && accountPassword(text) {
			answer, err := a.takePassword(methodKeyboard, &counted)
			if err != nil {
				return nil, err
			}
			answers[i] = answer
			continue
		}
		if !counted && a.asks >= maxAsks {
			return nil, errTries
		}
		answer, err := a.put(question{Kind: "prompt", Text: text, Echo: echo})
		if err != nil {
			return nil, err
		}
		if !counted {
			counted = true
			a.asks++
		}
		answers[i] = answer
	}
	return answers, nil
}

// accountPrompt matches the prompts that plainly ask for the account's
// password, once they are lowered and stripped of the colon at their end:
// `password`, `user@host's password`, `password for user@host`.
var accountPrompt = regexp.MustCompile(`^(password|\S+['’]s password|password for \S+)$`)

// accountPassword reports whether a hidden prompt asks for the account's
// password. Only a prompt that plainly does is answered as one; a code, a
// token, a new or repeated password and anything else is a prompt of its own
// kind, so that what was typed for the password is never given to it.
func accountPassword(prompt string) bool {
	text := strings.ToLower(strings.TrimSpace(prompt))
	text = strings.TrimSpace(strings.TrimRight(text, ":"))
	return accountPrompt.MatchString(text)
}

// takePassword returns the password for `method`: the one typed last when this
// method was not given it yet, else a new one from the person. `counted` tells
// whether the round already counts as a question.
func (a *authFlow) takePassword(method string, counted *bool) (string, error) {
	if a.hasCurrent && !a.offered[method] {
		a.offered[method] = true
		return a.current, nil
	}
	if !*counted && a.asks >= maxAsks {
		return "", errTries
	}
	answer, err := a.put(question{Kind: "password", User: a.c.cfg.User, Retry: a.passwords > 0})
	if err != nil {
		return "", err
	}
	if !*counted {
		*counted = true
		a.asks++
	}
	a.passwords++
	a.hasCurrent = true
	a.current = answer
	a.offered = map[string]bool{method: true}
	return answer, nil
}

// put asks the person one question and returns the answer. The deadline of
// reaching the host is off while the person thinks and on again after. A
// question that is declined ends the login; so does one that finds the
// connection closed. The connection counts the question until it is answered,
// which is what closing waits for.
func (a *authFlow) put(q question) (string, error) {
	if err := a.begin(); err != nil {
		return "", err
	}
	a.conn.SetDeadline(time.Time{})
	answer, ok := a.c.ask(q)
	a.conn.SetDeadline(time.Now().Add(a.c.reach))
	if err := a.finish(); err != nil {
		return "", err
	}
	if !ok {
		a.gaveUp = true
		return "", errGaveUp
	}
	return answer, nil
}

// begin counts a question as being asked, unless the connection is closed.
func (a *authFlow) begin() error {
	a.c.mu.Lock()
	defer a.c.mu.Unlock()
	if a.c.closed {
		return closedError("the SSH connection")
	}
	a.c.asking++
	return nil
}

// finish counts a question as answered and wakes a close that waits for it.
func (a *authFlow) finish() error {
	a.c.mu.Lock()
	defer a.c.mu.Unlock()
	a.c.asking--
	a.c.cond.Broadcast()
	if a.c.closed {
		return closedError("the SSH connection")
	}
	return nil
}

// hostKey accepts the host's key when the tailnet vouches for it, or for any
// when it vouches for none.
func (a *authFlow) hostKey(_ string, _ net.Addr, key ssh.PublicKey) error {
	if len(a.c.hostKeys) == 0 {
		return nil
	}
	offered := key.Marshal()
	for _, trusted := range a.c.hostKeys {
		if bytes.Equal(trusted.Marshal(), offered) {
			return nil
		}
	}
	a.hostKeyErr = newKindError(kindHostKey, "the host key of %s (%s) is not one the tailnet vouches for",
		a.c.cfg.Address, ssh.FingerprintSHA256(key))
	return a.hostKeyErr
}

// links finds the links in a banner.
var links = regexp.MustCompile(`https?://[^\s<>"']+`)

// checkPage returns the page a banner asks to confirm the login on, or "".
// Only one of the tailnet's own pages counts: a banner is whatever the computer
// writes, and it must not get a page of its choice before the person as
// Tailscale's.
func (a *authFlow) checkPage(message string) string {
	own := a.c.n.pages() + "/"
	for _, link := range links.FindAllString(message, -1) {
		if strings.HasPrefix(link, own) {
			return strings.TrimRight(link, ".,;:)")
		}
	}
	return ""
}

// said is the longest a message of the host is kept.
const saidMax = 500

// tidy makes a message of the host fit to be shown: control and direction
// characters dropped, whitespace collapsed, at most saidMax characters.
func tidy(message string) string {
	plain := strings.Map(func(r rune) rune {
		switch {
		case unicode.IsSpace(r):
			return ' '
		case unicode.IsControl(r) || unicode.Is(unicode.Cf, r):
			return -1
		}
		return r
	}, message)
	text := []rune(strings.Join(strings.Fields(plain), " "))
	if len(text) > saidMax {
		text = text[:saidMax]
	}
	return string(text)
}

// banner handles a message of the host sent before the login is through. A
// page to confirm on (checkPage), which is how Tailscale SSH asks for a check,
// is shown to the person only when the host's key is one the tailnet vouches
// for, and only one page in a login: a computer that wants a second, different
// one fails the login. The login goes on by itself when the person confirmed,
// so the deadline of reaching the host is off from then on. From any other
// computer a banner is only text, kept to say why a login failed.
func (a *authFlow) banner(message string) error {
	link := ""
	if len(a.c.hostKeys) > 0 {
		link = a.checkPage(message)
	}
	if link == "" {
		if text := tidy(message); text != "" {
			a.said = text
		}
		return nil
	}
	if a.page == link {
		return nil
	}
	if a.page != "" {
		a.pageErr = newKindError(kindDenied, "%s asked to confirm the login on more than one page", a.c.cfg.Address)
		return a.pageErr
	}
	a.page = link
	if err := a.begin(); err != nil {
		return err
	}
	a.conn.SetDeadline(time.Time{})
	a.c.ask(question{Kind: "browse", URL: link})
	return a.finish()
}

// withBanner adds what the host said to a failure of kind denied or failed.
func (a *authFlow) withBanner(err *kindError) *kindError {
	if a.said == "" || (err.kind != kindDenied && err.kind != kindFailed) {
		return err
	}
	return newKindError(err.kind, "%s (the computer said: %s)", err.message, a.said)
}
