//! Collecting the answers given on the phones' live surfaces, off the
//! daemon's loop.
//!
//! An approval answered on a Lock Screen waits at the gateway for its
//! host. While a grant's surface shows a question, one thread long-polls
//! `GET {gateway}/v1/grants/{grant}/answers?wait=25` with the grant's
//! secret and hands what arrives, still sealed, to the loop ([`Polled`]),
//! which alone opens and applies it. The thread stops at its next turn
//! once no question is shown, and goes on in place when one is shown again
//! before that. A grant that goes takes its poll along: the one request
//! that may be under way is the last made with its secret, and nothing it
//! brings is reported. A gateway that cannot be reached or fails is asked again
//! after the sender's wait ([`backoff`]); one that does not know the grant
//! any more ends the grant.

use std::{
	collections::BTreeMap,
	sync::{
		Arc,
		atomic::{AtomicU8, Ordering},
	},
	time::{Duration, Instant},
};

use serde::Deserialize;
use stencil_thread::{Builder, Qos};

use super::{
	Grant,
	send::{Verdict, backoff, roll, verdict},
};

/// How many seconds the gateway holds a poll open for an answer.
const WAIT_S: u64 = 25;

/// How long one poll may take, connecting and the gateway's wait included.
const POLL_TIMEOUT: Duration = Duration::from_secs(WAIT_S + 10);

/// The least a poll and the pause after it take together: a gateway that
/// answers "nothing" at once instead of holding the poll open is not asked
/// in a tight loop.
const LEAST_TURN: Duration = Duration::from_millis(200);

/// A poll's thread ends at its next turn: no question is shown.
const STOP: u8 = 0;

/// A poll's thread goes on.
const WANTED: u8 = 1;

/// A poll's thread ended.
const DONE: u8 = 2;

/// What a grant's poll brought.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::daemon) struct Polled {
	/// The grant's id.
	pub(in crate::daemon) grant: String,
	/// What the gateway had.
	pub(in crate::daemon) heard: Heard,
}

/// What the gateway had for a poll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::daemon) enum Heard {
	/// Answers, oldest first, each as its phone sealed it.
	Answers(Vec<String>),
	/// It does not know the grant or its secret any more (the status it
	/// answered): the grant is to be forgotten.
	Forget(u16),
	/// Nothing: ask again, no sooner than after the given time when the
	/// gateway failed or said so.
	Later(Option<Duration>),
}

/// The body of the gateway's answer to a poll.
#[derive(Deserialize)]
struct Answers {
	/// The queued answers, oldest first.
	answers: Vec<Sealed>,
}

/// One queued answer.
#[derive(Deserialize)]
struct Sealed {
	/// The reply as its phone sealed it.
	sealed: String,
}

/// What the gateway answering a poll with `status` and `body`, with the
/// `Retry-After` header `retry_after` if any, had: its answers on `2xx`
/// (none when the body does not read as them), the end of the grant as for
/// a push ([`verdict`]), else nothing yet: its own failures, a rate limit,
/// and a poll another one took the place of (`409`).
fn heard(status: u16, retry_after: Option<&str>, body: &[u8]) -> Heard {
	match verdict(status, retry_after) {
		Verdict::Sent => serde_json::from_slice::<Answers>(body).map_or_else(
			|error| {
				tracing::debug!(%error, "unreadable answers from the push gateway");
				Heard::Later(None)
			},
			|read| Heard::Answers(read.answers.into_iter().map(|a| a.sealed).collect()),
		),
		Verdict::Forget => Heard::Forget(status),
		Verdict::Retry(after) => Heard::Later(after),
		Verdict::Refuse | Verdict::Missing | Verdict::Gone => Heard::Later(None),
	}
}

/// The loop's handle on the polling threads.
pub(in crate::daemon) struct Poller {
	/// Tells the loop what each poll brought.
	report: Arc<dyn Fn(Polled) + Send + Sync>,
	/// Each grant's thread, by the grant's id: whether it is to go on
	/// ([`WANTED`], [`STOP`]) or ended ([`DONE`]).
	polls:  BTreeMap<String, Arc<AtomicU8>>,
}

impl Poller {
	/// A poller telling `report` (from its threads) what each poll brought.
	pub(in crate::daemon) fn new(report: impl Fn(Polled) + Send + Sync + 'static) -> Self {
		Self { report: Arc::new(report), polls: BTreeMap::new() }
	}

	/// Polls for `grant`'s answers from now on: its thread goes on when it
	/// has not ended yet, else a new one starts.
	pub(in crate::daemon) fn poll(&mut self, grant: &Grant) {
		let goes_on = self.polls.get(&grant.grant).is_some_and(|state| {
			state.load(Ordering::SeqCst) == WANTED
				|| state
					.compare_exchange(STOP, WANTED, Ordering::SeqCst, Ordering::SeqCst)
					.is_ok()
		});
		if goes_on {
			return;
		}
		let state = Arc::new(AtomicU8::new(WANTED));
		let report = Arc::clone(&self.report);
		let (id, secret) = (grant.grant.clone(), grant.secret.clone());
		let url = grant.answers_url(WAIT_S);
		let theirs = Arc::clone(&state);
		let spawned = Builder::new("tern-daemon-answers", Qos::Utility)
			.spawn(move || run(&id, &url, &secret, &theirs, &*report));
		match spawned {
			Ok(_) => {
				self.polls.insert(grant.grant.clone(), state);
			},
			Err(error) => tracing::error!(%error, "cannot start polling for answers"),
		}
	}

	/// Stops polling for grant `grant`'s answers once the poll under way
	/// returns.
	pub(in crate::daemon) fn stop(&self, grant: &str) {
		if let Some(state) = self.polls.get(grant) {
			let _ = state.compare_exchange(WANTED, STOP, Ordering::SeqCst, Ordering::SeqCst);
		}
	}

	/// Grant `grant` is gone: its poll stops and a grant given again
	/// starts anew.
	pub(in crate::daemon) fn forget(&mut self, grant: &str) {
		self.stop(grant);
		self.polls.remove(grant);
	}
}

impl Drop for Poller {
	fn drop(&mut self) {
		for grant in self.polls.keys() {
			self.stop(grant);
		}
	}
}

/// A grant's thread: polls `url` with `secret` and reports what arrives
/// until `state` says to stop or the gateway ends the grant.
fn run(
	grant: &str,
	url: &str,
	secret: &str,
	state: &AtomicU8,
	report: &(dyn Fn(Polled) + Send + Sync),
) {
	let agent = crate::http::agent(Some(POLL_TIMEOUT));
	let mut attempt = 0;
	loop {
		let stops = state
			.compare_exchange(STOP, DONE, Ordering::SeqCst, Ordering::SeqCst)
			.is_ok();
		if stops {
			return;
		}
		let began = Instant::now();
		let heard = poll(&agent, url, secret);
		// Told to stop meanwhile: what it brought is nobody's any more.
		if state.load(Ordering::SeqCst) != WANTED {
			continue;
		}
		match heard {
			Heard::Answers(answers) => {
				attempt = 0;
				if answers.is_empty() {
					std::thread::sleep(LEAST_TURN.saturating_sub(began.elapsed()));
				} else {
					report(Polled { grant: grant.to_owned(), heard: Heard::Answers(answers) });
				}
			},
			Heard::Forget(status) => {
				state.store(DONE, Ordering::SeqCst);
				report(Polled { grant: grant.to_owned(), heard: Heard::Forget(status) });
				return;
			},
			Heard::Later(after) => {
				let wait = backoff(attempt, roll()).max(after.unwrap_or_default());
				attempt = attempt.saturating_add(1);
				std::thread::sleep(wait);
			},
		}
	}
}

/// One poll of `url` with `secret`: what the gateway had (nothing yet
/// when it was not reached or its answer did not arrive whole).
fn poll(agent: &ureq::Agent, url: &str, secret: &str) -> Heard {
	let answer = agent
		.get(url)
		.header("Authorization", &format!("Bearer {secret}"))
		.header("Accept", stencil_filetype::mime::APPLICATION_JSON)
		.call();
	match answer {
		Ok(mut response) => {
			let status = response.status().as_u16();
			let retry_after = response
				.headers()
				.get("retry-after")
				.and_then(|value| value.to_str().ok())
				.map(str::to_owned);
			tracing::debug!(status, "the push gateway answered a poll");
			match response.body_mut().read_to_vec() {
				Ok(body) => heard(status, retry_after.as_deref(), &body),
				Err(error) => {
					tracing::debug!(%error, "cannot read the push gateway's answers");
					Heard::Later(None)
				},
			}
		},
		Err(error) => {
			tracing::debug!(%error, "cannot reach the push gateway for answers");
			Heard::Later(None)
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_poll_brings_its_answers_oldest_first_or_none() {
		let body = br#"{"answers":[{"sealed":"b25l"},{"sealed":"dHdv","later":true}]}"#;
		assert_eq!(
			heard(200, None, body),
			Heard::Answers(vec![String::from("b25l"), String::from("dHdv")])
		);
		assert_eq!(heard(200, None, br#"{"answers":[]}"#), Heard::Answers(Vec::new()));
		// A body that is not the gateway's is asked for again, not trusted.
		for broken in [&b"<html>"[..], b"{}", br#"{"answers":[{"seal":"x"}]}"#, b""] {
			assert_eq!(heard(200, None, broken), Heard::Later(None));
		}
	}

	#[test]
	fn a_poll_another_took_over_or_a_failing_gateway_is_asked_again_and_a_lost_grant_ends() {
		assert_eq!(heard(409, None, br#"{"error":"replaced"}"#), Heard::Later(None));
		for status in [400, 500, 502, 503] {
			assert_eq!(heard(status, None, b""), Heard::Later(None), "{status}");
		}
		assert_eq!(heard(429, Some("30"), b""), Heard::Later(Some(Duration::from_secs(30))));
		for status in [401, 404, 410] {
			assert_eq!(heard(status, None, br#"{"answers":[]}"#), Heard::Forget(status));
		}
	}
}
