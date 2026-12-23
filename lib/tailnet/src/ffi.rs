//! The C interface of the Go library (`stn.h`), loaded once on first use.
//!
//! The library is `libstencil_tailnet.so`, found by name where the app
//! packs it (Android), and elsewhere the file `STENCIL_TAILNET_LIB` names
//! (development). Targets that cannot load one (iOS, Windows) have none:
//! the crate compiles there and [`available`] is false.
//!
//! Callbacks get a context lent by [`lend`]: a strong reference to an `Arc`
//! that the library holds until the matching `*_close` returned, which
//! [`reclaim`] then takes back. A callback runs its Rust under [`guard`], so
//! a panic never unwinds into C.

use std::{
	borrow::Cow,
	ffi::{CStr, CString, OsString, c_char, c_void},
	panic::{AssertUnwindSafe, catch_unwind},
	ptr,
	sync::{Arc, OnceLock},
};

use libloading::Library;
use serde::Deserialize;
use stencil_i18n::tr;

use crate::Error;

/// The interface version this build speaks (`STN_ABI`).
const ABI: i32 = 1;

/// `stn_log_fn`: the library's log lines.
pub type LogFn = unsafe extern "C" fn(i32, *const c_char);
/// `stn_status_fn`: a node's whole status snapshot.
pub type StatusFn = unsafe extern "C" fn(*mut c_void, *const c_char);
/// `stn_packet_fn`: one datagram a socket received.
pub type PacketFn = unsafe extern "C" fn(*mut c_void, *const u8, *const u8, i32);
/// `stn_ask_fn`: a question of an SSH login, answered with a malloc'd string
/// or NULL.
pub type AskFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char;

/// Declares the function table: a field for each symbol, bound by name.
macro_rules! table {
	($($field:ident: $symbol:literal fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
		/// The library's functions, bound by name, and the library they live in.
		pub struct Api {
			/// Keeps the code the pointers below point into mapped for as long as
			/// they exist: the table is never dropped.
			_library: Library,
			$(
				#[doc = concat!("`", $symbol, "`.")]
				pub $field: unsafe extern "C" fn($($arg),*) $(-> $ret)?,
			)*
		}

		impl Api {
			/// Binds every symbol of `library`.
			fn bind(library: Library) -> Result<Self, libloading::Error> {
				$(
					// SAFETY: the type is the one `stn.h` declares for the symbol
					// (checked against the library by `stn_abi` right after), and
					// the pointer copied out is valid as long as `library`, which
					// the table keeps.
					let $field = *unsafe {
						library.get::<unsafe extern "C" fn($($arg),*) $(-> $ret)?>(
							concat!($symbol, "\0").as_bytes(),
						)
					}?;
				)*
				Ok(Self { $($field,)* _library: library })
			}
		}
	};
}

table! {
	abi:          "stn_abi" fn() -> i32;
	free:         "stn_free" fn(*mut c_char);
	log_to:       "stn_log_to" fn(LogFn, i32);
	open:         "stn_open" fn(*const c_char, StatusFn, *mut c_void, *mut *mut c_char) -> u64;
	login:        "stn_login" fn(u64, *mut *mut c_char) -> i32;
	logout:       "stn_logout" fn(u64, *mut *mut c_char) -> i32;
	close:        "stn_close" fn(u64);
	link_changed: "stn_link_changed" fn();
	udp_open:     "stn_udp_open" fn(u64, i32, PacketFn, *mut c_void, *mut *mut c_char) -> u64;
	udp_send:     "stn_udp_send" fn(u64, *const u8, *const u8, i32) -> i32;
	udp_close:    "stn_udp_close" fn(u64);
	ssh_new:      "stn_ssh_new" fn(u64, *const c_char, AskFn, *mut c_void, *mut *mut c_char) -> u64;
	ssh_login:    "stn_ssh_login" fn(u64, *mut *mut c_char) -> i32;
	ssh_run:      "stn_ssh_run" fn(u64, *const c_char, i32, i32, i32, *mut *mut c_char) -> i32;
	ssh_close:    "stn_ssh_close" fn(u64);
}

/// The table, or why there is none: loaded on first use, never twice.
static API: OnceLock<Result<Api, String>> = OnceLock::new();

/// Where the library is, if this build can have one: its name on Android,
/// where the package manager puts it.
#[cfg(target_os = "android")]
fn location() -> Option<OsString> {
	Some(OsString::from("libstencil_tailnet.so"))
}

/// Where the library is, if this build can have one: nowhere, as iOS and
/// Windows load none.
#[cfg(any(target_os = "ios", windows))]
const fn location() -> Option<OsString> {
	None
}

/// Where the library is, if this build can have one: the file
/// `STENCIL_TAILNET_LIB` names.
#[cfg(not(any(target_os = "android", target_os = "ios", windows)))]
fn location() -> Option<OsString> {
	std::env::var_os("STENCIL_TAILNET_LIB").filter(|path| !path.is_empty())
}

/// Whether this build has the library. Loads nothing.
pub fn available() -> bool {
	location().is_some()
}

/// The function table, loading the library on first use.
pub fn api() -> Result<&'static Api, Error> {
	API.get_or_init(load)
		.as_ref()
		.map_err(|message| Error::Unavailable(message.clone()))
}

/// The function table if the library was loaded already: what has to act on
/// nodes that exist only once it is, and loads nothing itself.
pub fn loaded() -> Option<&'static Api> {
	API.get()?.as_ref().ok()
}

/// Loads the library, checks its interface version and sends its log to
/// `tracing`.
fn load() -> Result<Api, String> {
	let path = location().ok_or_else(|| tr!("unavailable.none").into_owned())?;
	let shown = path.to_string_lossy();
	// SAFETY: loading runs the library's initializers, which are those of
	// this project's own Go library (a Go runtime start); it is loaded once
	// and never unloaded.
	let library = unsafe { Library::new(&path) }
		.map_err(|error| tr!("unavailable.load", path = &*shown, error = error.to_string()))?;
	let api = Api::bind(library)
		.map_err(|error| tr!("unavailable.load", path = &*shown, error = error.to_string()))?;
	// SAFETY: `stn_abi` takes nothing and only returns a constant.
	let found = unsafe { (api.abi)() };
	if found != ABI {
		return Err(tr!("unavailable.abi", path = &*shown, found = found, expected = ABI));
	}
	let verbose = tracing::enabled!(target: "stencil_tailnet", tracing::Level::DEBUG);
	// SAFETY: `log` has the type `stn_log_fn` and lives for the whole
	// process; the library may call it from any thread.
	unsafe { (api.log_to)(log, i32::from(verbose)) };
	Ok(api)
}

/// The library's log line, as a `tracing` event of target `stencil_tailnet`.
unsafe extern "C" fn log(level: i32, text: *const c_char) {
	guard(|| {
		// SAFETY: the library passes a NUL-terminated string that lives for
		// the call.
		let Some(text) = (unsafe { text_of(text) }) else {
			return;
		};
		let text = text.trim_end();
		match level {
			0 => tracing::error!(target: "stencil_tailnet", "{text}"),
			1 => tracing::warn!(target: "stencil_tailnet", "{text}"),
			2 => tracing::info!(target: "stencil_tailnet", "{text}"),
			_ => tracing::debug!(target: "stencil_tailnet", "{text}"),
		}
	});
}

/// Runs `f` so that a panic ends only it: the panic hook has reported it,
/// and nothing unwinds into the library that called a callback.
pub fn guard<R>(f: impl FnOnce() -> R) -> Option<R> {
	catch_unwind(AssertUnwindSafe(f)).ok()
}

/// A string the library passed in, or `None` for NULL.
///
/// # Safety
///
/// `text` is NULL or points to a NUL-terminated string valid for `'a`.
pub unsafe fn text_of<'a>(text: *const c_char) -> Option<Cow<'a, str>> {
	if text.is_null() {
		return None;
	}
	// SAFETY: not NULL, and valid and terminated by the caller's promise.
	Some(unsafe { CStr::from_ptr(text) }.to_string_lossy())
}

/// `text` as a C string.
pub fn c_string(text: &str) -> Result<CString, Error> {
	CString::new(text).map_err(|_| Error::Failed(tr!("error.nul").into_owned()))
}

/// `text` in memory from `malloc`, which the library takes over and frees
/// with `free`; NULL when `text` holds a NUL or memory is out.
pub fn malloc_text(text: &str) -> *mut c_char {
	let Ok(text) = CString::new(text) else {
		return ptr::null_mut();
	};
	let bytes = text.as_bytes_with_nul();
	// SAFETY: `malloc` has no preconditions; the size is not zero.
	let out = unsafe { libc::malloc(bytes.len()) }.cast::<c_char>();
	if !out.is_null() {
		// SAFETY: `out` holds `bytes.len()` writable bytes and is new, so it
		// overlaps nothing.
		unsafe { ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), out, bytes.len()) };
	}
	out
}

/// Lends `value` to the library as a callback's context: a strong reference
/// that lives until [`reclaim`].
pub fn lend<T>(value: &Arc<T>) -> *mut c_void {
	Arc::into_raw(Arc::clone(value)).cast_mut().cast()
}

/// Takes back the reference [`lend`] gave out for `value`.
///
/// # Safety
///
/// `value` was lent once and not reclaimed yet, and the library will not use
/// that context any more: its `*_close` returned, or it never kept the
/// context.
pub unsafe fn reclaim<T>(value: &Arc<T>) {
	// SAFETY: the caller promises one lent reference is outstanding, which
	// this releases.
	unsafe { Arc::decrement_strong_count(Arc::as_ptr(value)) };
}

/// The value a callback's `ctx` stands for.
///
/// # Safety
///
/// `ctx` came from [`lend`] with a `T`, and is not reclaimed during `'a`.
pub const unsafe fn borrow<'a, T>(ctx: *mut c_void) -> &'a T {
	// SAFETY: `lend` made it from an `Arc<T>`, which the lent reference
	// keeps alive.
	unsafe { &*ctx.cast_const().cast::<T>() }
}

/// What the library says when a call fails: `{"kind","message"}`.
#[derive(Deserialize)]
struct Wire {
	/// What failed, one of a fixed few.
	kind:    String,
	/// What failed, in English.
	message: String,
}

/// The error of the library's `kind` and `message`.
pub fn error_of(kind: &str, message: String) -> Error {
	match kind {
		"unreachable" => Error::Unreachable(message),
		"refused" => Error::Refused(message),
		"denied" => Error::Denied(message),
		"host_key" => Error::HostKey(message),
		"not_running" => Error::NotRunning,
		"closed" => Error::Closed,
		_ => Error::Failed(message),
	}
}

/// The `error` out parameter of one library call: the library sets it to a
/// malloc'd string when the call fails, which this frees.
pub struct Failure {
	/// The table whose `stn_free` frees the string.
	api: &'static Api,
	/// The string, or NULL.
	raw: *mut c_char,
}

impl Failure {
	/// An empty slot for a call of `api`.
	pub const fn new(api: &'static Api) -> Self {
		Self { api, raw: ptr::null_mut() }
	}

	/// The `char **error` to pass.
	pub const fn slot(&mut self) -> *mut *mut c_char {
		&raw mut self.raw
	}

	/// `handle` of a call that returns 0 for failure, else the error.
	pub fn handle(self, handle: u64) -> Result<u64, Error> {
		if handle == 0 {
			Err(self.error())
		} else {
			Ok(handle)
		}
	}

	/// `code` of a call that returns -1 for failure, else the error.
	pub fn status(self, code: i32) -> Result<i32, Error> {
		if code < 0 {
			Err(self.error())
		} else {
			Ok(code)
		}
	}

	/// What the library said, as an error.
	fn error(self) -> Error {
		// SAFETY: `raw` is NULL or the NUL-terminated string the library
		// set, which stays until `drop` frees it.
		let Some(text) = (unsafe { text_of(self.raw) }) else {
			return Error::Failed(tr!("error.no_reason").into_owned());
		};
		match serde_json::from_str::<Wire>(&text) {
			Ok(wire) => error_of(&wire.kind, wire.message),
			Err(_) => Error::Failed(text.into_owned()),
		}
	}
}

impl Drop for Failure {
	fn drop(&mut self) {
		if !self.raw.is_null() {
			// SAFETY: the string came from the library, which asks for
			// `stn_free`, and nothing reads it any more.
			unsafe { (self.api.free)(self.raw) };
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn kinds_map_to_errors() {
		assert!(matches!(error_of("unreachable", "x".into()), Error::Unreachable(m) if m == "x"));
		assert!(matches!(error_of("refused", "x".into()), Error::Refused(_)));
		assert!(matches!(error_of("denied", "x".into()), Error::Denied(_)));
		assert!(matches!(error_of("host_key", "x".into()), Error::HostKey(_)));
		assert!(matches!(error_of("not_running", "x".into()), Error::NotRunning));
		assert!(matches!(error_of("closed", "x".into()), Error::Closed));
		assert!(matches!(error_of("failed", "x".into()), Error::Failed(_)));
		assert!(matches!(error_of("something new", "x".into()), Error::Failed(m) if m == "x"));
	}

	#[test]
	fn answers_are_malloced_c_strings() {
		let raw = malloc_text("hunter2");
		assert!(!raw.is_null());
		// SAFETY: `malloc_text` returned a NUL-terminated string, freed once
		// right after.
		let text = unsafe { CStr::from_ptr(raw) }.to_str().unwrap().to_owned();
		// SAFETY: `raw` came from `malloc` and is not used again.
		unsafe { libc::free(raw.cast()) };
		assert_eq!(text, "hunter2");
		assert!(malloc_text("a\0b").is_null());
	}
}
