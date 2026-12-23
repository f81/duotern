/*
 * The C interface of the embedded Tailscale node library: tsnet behind plain C.
 *
 * Every function may be called from any thread. Handles are never 0, and a
 * handle that is unknown or closed is an error of kind "closed", never a crash.
 * Strings and buffers passed in, and those handed to callbacks, live only for
 * the call: copy what must stay.
 *
 * A function that fails returns 0 (handles) or -1 and, when `error` is not
 * NULL, sets `*error` to a malloc'd `{"kind":"...","message":"..."}` that the
 * caller frees with stn_free. On success `*error` is set to NULL. The kinds:
 *
 *   unreachable  no answer, or one that came too late
 *   refused      nothing listens on the port
 *   denied       the login was refused
 *   host_key     the host key is not one the tailnet vouches for
 *   not_running  the node is not up
 *   closed       the thing was closed meanwhile
 *   failed       anything else
 *
 * Messages are English and name what failed.
 *
 * Addresses (`from`, `to`) are 18 bytes: the 16 bytes of an IPv6 address (an
 * IPv4 one is mapped, ::ffff:a.b.c.d), then the port, big-endian.
 *
 * No call, and no callback, ever lets a Go panic cross this interface: a panic
 * is logged and the call fails.
 */
#ifndef STN_H
#define STN_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* The version of this interface; stn_abi returns it. A caller built against a
 * different one must not use the library. */
#define STN_ABI 1

/* Receives a line of the library's log. `level` is 0 error, 1 warn, 2 info,
 * 3 debug. `text` has no newline. Called from any thread, any number at once:
 * it must be thread safe and must not call back into the library. */
typedef void (*stn_log_fn)(int32_t level, const char *text);

/* Receives a whole snapshot of a node: `{"status": <the node's status as
 * `tailscale status --json` prints it, BackendState and AuthURL included>,
 * "error": "<the node's last error, or empty>"}`. Called on one library thread
 * at a time per node, once within 100 ms of stn_open (possibly before stn_open
 * returned: `ctx` is all it may rely on), then after every change, at most
 * five times a second. It must not call stn_close, and stn_close does not
 * return while it runs. */
typedef void (*stn_status_fn)(void *ctx, const char *json);

/* Receives a datagram of a UDP socket: `from` is 18 bytes, `data` the payload.
 * Called on one library thread at a time per socket, never after
 * stn_udp_close returned. It must not call stn_udp_close. */
typedef void (*stn_packet_fn)(void *ctx, const uint8_t *from, const uint8_t *data, int32_t len);

/* Puts a question to a person during an SSH login: `json` is one of
 *   {"kind":"password","user":"...","retry":false}
 *   {"kind":"prompt","text":"Verification code:","echo":true}
 *   {"kind":"browse","url":"https://..."}
 * `url` is always a page of the tailnet's own control server (Tailscale SSH's
 * check mode), from a computer whose host key the tailnet vouches for; any
 * other link in what a computer says is ignored, and a second one ends the
 * login.
 * The answer of the first two is the text itself, malloc'd (the library frees
 * it); NULL gives the login up and fails it with "denied". The answer of
 * "browse" is ignored (return NULL): the login goes on by itself once the
 * person confirmed at that address. Called on the thread of stn_ssh_login, and
 * it may block for as long as the person takes. */
typedef char *(*stn_ask_fn)(void *ctx, const char *json);

#ifndef STN_EXPORTING

/* The version of this interface, STN_ABI. */
int32_t stn_abi(void);

/* Frees a string the library returned in `*error`. NULL is fine. */
void stn_free(char *text);

/* Sends the library's log lines to `log`, or nowhere when it is NULL. With
 * `verbose` not 0 the debug lines (the node's own chatter among them) come too.
 * Logs are never uploaded anywhere. */
void stn_log_to(stn_log_fn log, int32_t verbose);

/* Opens a node of a tailnet and returns its handle; the node starts in the
 * background within 200 ms. `config` is a JSON object of strings:
 * {"dir","hostname","app","device","os_version","control"}. `dir` is the
 * node's state directory (its keys and login: the caller keeps it private and
 * out of backups), `hostname` what the node is called, `app`, `device` and
 * `os_version` what the control server shows of this device, `control` the
 * control server's URL, empty for Tailscale's own. With no login saved in `dir`
 * the node begins one at once; its URL arrives in the status. `status` is
 * called as described at stn_status_fn. */
uint64_t stn_open(const char *config, stn_status_fn status, void *ctx, char **error);

/* Begins a new interactive login of the node (an expired key, a login given up
 * and begun again); its URL arrives with a status. Returns 0, or -1. */
int32_t stn_login(uint64_t node, char **error);

/* Signs the node out at the control server, waiting at most 5 seconds, and
 * leaves it needing a login. Its directory may then be deleted. Returns 0, or
 * -1 ("unreachable" when the control server did not answer in time). */
int32_t stn_logout(uint64_t node, char **error);

/* Closes the node and its sockets and SSH connections, and returns when all of
 * that is done: no callback of the node, its sockets or its connections runs
 * after it returned. Not from a callback. An SSH question that waits for a
 * person must have been answered (NULL) first. The handle is invalid after. */
void stn_close(uint64_t node);

/* Tells every node that the device's network may have changed (the app came
 * back to the front, a connection changed): sockets are rebound and relay
 * connections made again so that existing connections recover within a second
 * or two. Returns at once; the work is done in the background. */
void stn_link_changed(void);

/* Opens a UDP socket on the node's own tailnet address of one family (`v6` not
 * 0: IPv6), on a free port, and returns its handle. Fails with "not_running"
 * unless the node is Running and has such an address. Datagrams that arrive go
 * to `packet`. */
uint64_t stn_udp_open(uint64_t node, int32_t v6, stn_packet_fn packet, void *ctx, char **error);

/* Sends `len` bytes of `data` to the 18-byte address `to`, which must be of the
 * socket's family. Never blocks. Returns 0, or -1 for a datagram dropped. */
int32_t stn_udp_send(uint64_t socket, const uint8_t *to, const uint8_t *data, int32_t len);

/* Closes the socket and returns once `packet` has returned and will not be
 * called again. Not from `packet`. */
void stn_udp_close(uint64_t socket);

/* Prepares an SSH connection to a computer through the node (nothing goes over
 * the network yet) and returns its handle. `config` is
 * {"address":"100.97.1.2:22","user":"...","key":"...","host_keys":[...],
 * "timeout_ms":15000}: `address` that of a computer now in the tailnet (the
 * login goes through the tailnet or fails with "unreachable", never over the
 * device's own network), `key` an OpenSSH PEM private key or empty, `host_keys`
 * the authorized_keys-style host keys the tailnet vouches for (Tailscale SSH),
 * or empty, in which case any host key is taken because the tailnet already
 * proved which machine the address is. `timeout_ms` bounds reaching the host,
 * not the questions put to a person. `ask` is called as described at
 * stn_ask_fn. */
uint64_t stn_ssh_new(uint64_t node, const char *config, stn_ask_fn ask, void *ctx, char **error);

/* Reaches the host and logs in; blocks until it is done. The methods, in
 * order: none (Tailscale SSH), the key, keyboard-interactive, password; three
 * questions to the person in all, a password given to one of the last two
 * being offered to the other before asking again. Returns 0, or -1: "denied"
 * (refused, or given up), "host_key", "unreachable", "refused", "not_running",
 * "closed". */
int32_t stn_ssh_login(uint64_t ssh, char **error);

/* Runs `command` on the host without a terminal, after the login, and blocks
 * until it ended. Returns its exit status, 0 to 255 (255 also when a signal
 * ended it), or -1 with `error` set. The call owns the descriptors `in`, `out`
 * and `err` and closes them, on every path; `in` may be -1 (no input). Give it
 * pipe ends of your own, that nothing else shares, and close the other ends
 * yourself. A command that ends while its input is still being written is not
 * waited for. Several may run at once on one login. */
int32_t stn_ssh_run(uint64_t ssh, const char *command, int32_t in, int32_t out, int32_t err, char **error);

/* Closes the connection from any thread, in any state: stn_ssh_login and
 * stn_ssh_run in progress fail with "closed". Returns once no `ask` runs any
 * more: make a question that waits for a person return NULL first. */
void stn_ssh_close(uint64_t ssh);

#endif /* STN_EXPORTING */

#ifdef __cplusplus
}
#endif

#endif /* STN_H */
