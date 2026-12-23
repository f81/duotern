//! What is being said: one message from the press that starts it to its
//! delivery.
//!
//! [`Voice`] holds the words and nothing else. Presses, the recognizer's
//! events and the clock go in, and what to do about them ([`Do`]) comes out,
//! so a trigger, the pad and a tile on the board all behave alike.
//!
//! Talk is held, like a walkie-talkie's key. Let go, the last words settle
//! and the message leaves [`LEAVE_MS`] later. Until then talking on adds to
//! it, and taking it back keeps it as a draft, whose words can be picked and
//! said again. A quick press ([`TAP_MS`]) listens on with nothing held until
//! the next one.

use std::ops::Range;

use stencil_window::system::{SpeechError, SpeechEvent};

/// A press shorter than this (ms) keeps listening once let go.
pub const TAP_MS: f64 = 250.0;
/// How long a message can be taken back before it goes out (ms;
/// `duo-lower.css` drains the button over it).
pub const LEAVE_MS: f64 = 1200.0;

/// Where a message stands.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Phase {
	/// Nothing is said.
	#[default]
	Idle,
	/// It listens.
	Listening {
		/// When talk was pressed (document clock, ms).
		since: f64,
		/// Talk is held down, so letting go ends it.
		held:  bool,
		/// The microphone is open.
		open:  bool,
	},
	/// Talk was let go and the last words settle.
	Settling,
	/// It goes out at this time (document clock, ms).
	Leaving(f64),
	/// It was taken back, or waits to be sent by hand.
	Draft,
}

/// What to do about something that happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Do {
	/// Start listening, over whatever listens now.
	Listen,
	/// Stop listening once the last words settled.
	Settle,
	/// Stop listening and drop what did not settle.
	Hush,
	/// Send this message.
	Send(String),
	/// Say that nothing was heard, or why listening failed.
	Unheard(Option<SpeechError>),
}

/// The message being said.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Voice {
	phase:  Phase,
	/// The words that stand.
	text:   String,
	/// The part of `text` (bytes) that what is heard takes the place of.
	slot:   Range<usize>,
	/// What was heard since talk was pressed, settled.
	heard:  String,
	/// What is being heard, which may still change.
	live:   String,
	/// The whole message as it may have been meant too, likeliest first.
	others: Vec<String>,
	/// The picked words of a draft ([`words`] of `text`).
	picked: Option<Range<usize>>,
	/// Let go, it stays a draft: one is being fixed.
	fixing: bool,
}

impl Voice {
	/// Where it stands.
	pub const fn phase(&self) -> Phase {
		self.phase
	}

	/// Whether the recognizer is at work on it.
	pub const fn listens(&self) -> bool {
		matches!(self.phase, Phase::Listening { .. } | Phase::Settling)
	}

	/// Whether it is a draft, or one being fixed.
	pub const fn drafts(&self) -> bool {
		matches!(self.phase, Phase::Draft) || (self.fixing && self.listens())
	}

	/// The message as it reads now: the words before what is being heard,
	/// that (until anything is heard, the words it takes the place of), and
	/// the words after it.
	pub fn reads(&self) -> [String; 3] {
		if !self.listens() {
			return [self.text.clone(), String::new(), String::new()];
		}
		let live = join(self.heard.clone(), &self.live);
		let [before, slot, after] =
			[0..self.slot.start, self.slot.clone(), self.slot.end..self.text.len()]
				.map(|part| self.text[part].trim().to_owned());
		[before, if live.is_empty() { slot } else { live }, after]
	}

	/// The other ways a draft may have been meant.
	pub fn others(&self) -> &[String] {
		&self.others
	}

	/// The picked words of a draft, among its [`words`].
	pub fn picked(&self) -> Range<usize> {
		self.picked.clone().unwrap_or_default()
	}

	/// Talk is pressed at `now`: listens, for more of a message that did not
	/// go out yet or in place of a draft's picked words. Pressed while it
	/// listens with nothing held, it is done.
	pub fn press(&mut self, now: f64) -> Do {
		match self.phase {
			Phase::Listening { .. } => return self.finish(),
			Phase::Idle => *self = Self::default(),
			Phase::Settling => {
				self.keep();
			},
			Phase::Leaving(_) => self.slot = self.text.len()..self.text.len(),
			Phase::Draft => {
				let end = self.text.len();
				self.slot = self.picked_bytes().unwrap_or(end..end);
				self.picked = None;
				self.fixing = true;
			},
		}
		self.phase = Phase::Listening { since: now, held: true, open: false };
		Do::Listen
	}

	/// Talk is let go at `now`.
	pub fn release(&mut self, now: f64) -> Option<Do> {
		let Phase::Listening { since, held: held @ true, .. } = &mut self.phase else {
			return None;
		};
		if now - *since < TAP_MS {
			*held = false;
			return None;
		}
		Some(self.finish())
	}

	/// Listens on whatever is let go.
	pub const fn lock(&mut self) {
		if let Phase::Listening { held, .. } = &mut self.phase {
			*held = false;
		}
	}

	/// Nothing more is said: the last words settle.
	const fn finish(&mut self) -> Do {
		self.phase = Phase::Settling;
		Do::Settle
	}

	/// Drops what was said since talk was pressed; what stood before is a
	/// draft again.
	pub fn cancel(&mut self) -> Option<Do> {
		if !self.listens() {
			return None;
		}
		self.heard.clear();
		self.live.clear();
		self.others.clear();
		self.phase = if self.text.is_empty() {
			Phase::Idle
		} else {
			Phase::Draft
		};
		Some(Do::Hush)
	}

	/// The recognizer heard `event`, at `now`.
	pub fn hear(&mut self, event: &SpeechEvent, now: f64) -> Option<Do> {
		match &mut self.phase {
			// Until its microphone opens there is nothing to hear, but that it
			// never will.
			Phase::Listening { open, .. } => {
				*open |= *event == SpeechEvent::Listening;
				if !*open && !matches!(event, SpeechEvent::Ended(_)) {
					return None;
				}
			},
			Phase::Settling => {},
			_ => return None,
		}
		match event {
			SpeechEvent::Listening | SpeechEvent::Level(_) => None,
			SpeechEvent::Partial(text) => {
				self.live.clone_from(text);
				None
			},
			SpeechEvent::Settled(texts) => {
				let (said, others) = texts.split_first()?;
				self.others = others
					.iter()
					.map(|other| {
						let heard = join(self.heard.clone(), other);
						splice(&self.text, self.slot.clone(), &heard).0
					})
					.collect();
				self.heard = join(std::mem::take(&mut self.heard), said);
				self.live.clear();
				None
			},
			SpeechEvent::Ended(error) => self.ended(error.clone(), now),
		}
	}

	/// The recognizer is done, at `now`: the message leaves, unless a draft
	/// is being fixed or something cut it short.
	fn ended(&mut self, error: Option<SpeechError>, now: f64) -> Option<Do> {
		let cut = error.is_some() || matches!(self.phase, Phase::Listening { .. });
		let heard = self.keep();
		if self.text.is_empty() {
			*self = Self::default();
			return Some(Do::Unheard(error));
		}
		self.phase = if heard && !cut && !self.fixing {
			Phase::Leaving(now + LEAVE_MS)
		} else {
			Phase::Draft
		};
		(error.is_some() || !heard).then_some(Do::Unheard(error))
	}

	/// Puts what was heard where it goes; more goes right after it. Whether
	/// anything was heard.
	fn keep(&mut self) -> bool {
		let live = std::mem::take(&mut self.live);
		let said = join(std::mem::take(&mut self.heard), &live);
		if said.is_empty() {
			return false;
		}
		let (text, end) = splice(&self.text, self.slot.clone(), &said);
		self.text = text;
		self.slot = end..end;
		true
	}

	/// When [`Self::tick`] next does something (document clock, ms).
	pub const fn due(&self) -> Option<f64> {
		match self.phase {
			Phase::Leaving(at) => Some(at),
			_ => None,
		}
	}

	/// The clock reached `now`: a message whose time came goes out.
	pub fn tick(&mut self, now: f64) -> Option<Do> {
		self.due().filter(|&at| now >= at)?;
		self.send()
	}

	/// Sends the message at once.
	pub fn send(&mut self) -> Option<Do> {
		if !matches!(self.phase, Phase::Leaving(_) | Phase::Draft) {
			return None;
		}
		Some(Do::Send(std::mem::take(self).text))
	}

	/// Sends what stands at once, for a message to someone else to start.
	/// What did not settle yet goes as it was heard.
	pub fn hand_over(&mut self) -> Option<Do> {
		self.keep();
		let text = std::mem::take(self).text;
		(!text.is_empty()).then_some(Do::Send(text))
	}

	/// Keeps a message on its way out as a draft; whether one was.
	pub const fn take_back(&mut self) -> bool {
		let leaving = matches!(self.phase, Phase::Leaving(_));
		if leaving {
			self.phase = Phase::Draft;
		}
		leaving
	}

	/// Drops the message.
	pub fn discard(&mut self) -> Option<Do> {
		std::mem::take(self).listens().then_some(Do::Hush)
	}

	/// Stops listening and keeps what was said so far as a draft.
	pub fn hold(&mut self) -> Option<Do> {
		let listens = self.listens();
		self.keep();
		let text = std::mem::take(self).text;
		if !text.is_empty() {
			self.draft(text);
		}
		listens.then_some(Do::Hush)
	}

	/// Makes `text` the draft: what it was sent to would not take it.
	pub fn draft(&mut self, text: String) {
		*self = Self { phase: Phase::Draft, text, ..Self::default() };
	}

	/// Sends `text`, written ahead, as if it had just been said at `now`.
	pub fn leave(&mut self, text: String, now: f64) {
		*self = Self { phase: Phase::Leaving(now + LEAVE_MS), text, ..Self::default() };
	}

	/// Picks word `index` of the draft for what is said next to replace: on
	/// its own, together with picked words beside it, or no longer when it
	/// was the only one.
	pub fn pick(&mut self, index: usize) {
		let picked = self.picked();
		self.picked = if index + 1 == picked.start || (!picked.is_empty() && index == picked.end) {
			Some(picked.start.min(index)..picked.end.max(index + 1))
		} else if picked == (index..index + 1) {
			None
		} else {
			Some(index..index + 1)
		};
	}

	/// Takes the picked words out of the draft; with no word left there is
	/// none.
	pub fn cut(&mut self) {
		let Some(slot) = self.picked_bytes() else {
			return;
		};
		let text = splice(&self.text, slot, "").0;
		if text.is_empty() {
			*self = Self::default();
		} else {
			self.draft(text);
		}
	}

	/// Makes the draft the other way `index` it may have been meant, which
	/// the one it was takes the place of.
	pub fn choose(&mut self, index: usize) {
		if let Some(other) = self.others.get_mut(index) {
			std::mem::swap(&mut self.text, other);
			self.picked = None;
		}
	}

	/// Where the picked words stand in the text.
	fn picked_bytes(&self) -> Option<Range<usize>> {
		let words = words(&self.text);
		let picked = words.get(self.picked.clone()?)?;
		Some(picked.first()?.start..picked.last()?.end)
	}
}

/// `text` with `slot` of it replaced by `said`, spaced as its script is, and
/// where `said` ends in it.
fn splice(text: &str, slot: Range<usize>, said: &str) -> (String, usize) {
	let before = join(text[..slot.start].trim_end().to_owned(), said);
	let end = before.len();
	(join(before, text[slot.end..].trim_start()), end)
}

/// `a` and `b` as one text: a space between them where their script has one
/// between words.
fn join(mut a: String, b: &str) -> String {
	if let (Some(last), Some(first)) = (a.chars().next_back(), b.chars().next())
		&& (Script::of(last) == Script::Spaced || Script::of(first) == Script::Spaced)
		&& !matches!(first, ',' | '.' | ';' | ':' | '!' | '?' | ')')
	{
		a.push(' ');
	}
	a.push_str(b);
	a
}

/// How a character's script sets words apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Script {
	/// By spaces.
	Spaced,
	/// Chinese characters, by nothing.
	Han,
	/// What ends a Japanese word.
	Hiragana,
	/// Loan words in Japanese.
	Katakana,
	/// Chinese and Japanese punctuation.
	Mark,
}

impl Script {
	const fn of(c: char) -> Self {
		match c {
			'\u{3005}'
			| '\u{3400}'..='\u{9FFF}'
			| '\u{F900}'..='\u{FAFF}'
			| '\u{20000}'..='\u{3FFFF}' => Self::Han,
			'\u{3040}'..='\u{309F}' => Self::Hiragana,
			'\u{30A0}'..='\u{30FF}' | '\u{31F0}'..='\u{31FF}' | '\u{FF66}'..='\u{FF9F}' => {
				Self::Katakana
			},
			'\u{3001}'..='\u{303F}' | '！' | '（' | '）' | '，' | '．' | '：' | '；' | '？' => {
				Self::Mark
			},
			_ => Self::Spaced,
		}
	}
}

/// The words of `text` (bytes), each with the punctuation after it: what
/// stands between spaces, each character of Chinese, and Japanese by where
/// its kana change.
pub fn words(text: &str) -> Vec<Range<usize>> {
	let japanese = text
		.chars()
		.any(|c| matches!(Script::of(c), Script::Hiragana | Script::Katakana));
	let mut words: Vec<Range<usize>> = Vec::new();
	let mut last = None;
	for (at, c) in text.char_indices() {
		if c.is_whitespace() {
			last = None;
			continue;
		}
		let script = Script::of(c);
		let starts = last.is_none_or(|last| match (last, script) {
			(Script::Han, Script::Han) => !japanese,
			(a, b) if a == b => false,
			(_, Script::Mark) => false,
			(Script::Han | Script::Katakana, Script::Hiragana) => false,
			_ => true,
		});
		match words.last_mut() {
			Some(word) if !starts => word.end = at + c.len_utf8(),
			_ => words.push(at..at + c.len_utf8()),
		}
		last = Some(script);
	}
	words
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Says `texts` (each a stretch, its likeliest reading first) from `at`
	/// on, held for a second.
	fn say(voice: &mut Voice, at: f64, texts: &[&[&str]]) -> Option<Do> {
		assert_eq!(voice.press(at), Do::Listen);
		assert_eq!(voice.hear(&SpeechEvent::Listening, at), None);
		for texts in texts {
			let texts = texts.iter().map(|&text| text.to_owned()).collect();
			assert_eq!(voice.hear(&SpeechEvent::Settled(texts), at), None);
		}
		assert_eq!(voice.release(at + 1000.0), Some(Do::Settle));
		voice.hear(&SpeechEvent::Ended(None), at + 1000.0)
	}

	fn sent(text: &str) -> Option<Do> {
		Some(Do::Send(text.to_owned()))
	}

	fn word(voice: &Voice, index: usize) -> String {
		let text = voice.reads().concat();
		text[words(&text)[index].clone()].to_owned()
	}

	#[test]
	fn letting_go_sends_what_was_said_a_moment_later() {
		let mut voice = Voice::default();
		assert_eq!(say(&mut voice, 0.0, &[&["Run the tests"], &["and fix them"]]), None);
		assert_eq!(voice.due(), Some(1000.0 + LEAVE_MS));
		assert_eq!(voice.tick(1000.0 + LEAVE_MS - 1.0), None);
		assert_eq!(voice.tick(1000.0 + LEAVE_MS), sent("Run the tests and fix them"));
		assert_eq!(voice, Voice::default());
	}

	#[test]
	fn talking_on_before_it_goes_out_adds_to_it() {
		let mut voice = Voice::default();
		say(&mut voice, 0.0, &[&["Run the tests"]]);
		say(&mut voice, 1500.0, &[&["then commit."]]);
		assert_eq!(voice.tick(1000.0 + LEAVE_MS), None, "its time starts over");
		assert_eq!(voice.tick(2500.0 + LEAVE_MS), sent("Run the tests then commit."));
	}

	#[test]
	fn a_quick_press_listens_on_until_the_next() {
		let mut voice = Voice::default();
		voice.press(0.0);
		voice.hear(&SpeechEvent::Listening, 10.0);
		assert_eq!(voice.release(TAP_MS - 1.0), None);
		voice.hear(&SpeechEvent::Partial("still here".to_owned()), 5000.0);
		assert_eq!(voice.press(9000.0), Do::Settle);
		assert_eq!(voice.release(9050.0), None, "the press that ended it is let go");
		// The recognizer never settled it: what it heard stands.
		voice.hear(&SpeechEvent::Ended(None), 9100.0);
		assert_eq!(voice.send(), sent("still here"));
	}

	#[test]
	fn a_draft_is_fixed_by_saying_its_picked_words_again() {
		let mut voice = Voice::default();
		say(&mut voice, 0.0, &[&["Rename the user form to login"]]);
		assert!(voice.take_back());
		assert_eq!(voice.tick(99_000.0), None, "a draft waits");
		voice.pick(2);
		voice.pick(3);
		assert_eq!(voice.picked(), 2..4);
		voice.press(10_000.0);
		assert!(voice.drafts(), "it is still the draft being fixed");
		assert_eq!(voice.reads(), ["Rename the", "user form", "to login"].map(str::to_owned));
		voice.hear(&SpeechEvent::Listening, 10_000.0);
		voice.hear(&SpeechEvent::Partial("session".to_owned()), 10_000.0);
		assert_eq!(voice.reads(), ["Rename the", "session", "to login"].map(str::to_owned));
		voice.release(11_000.0);
		voice.hear(&SpeechEvent::Settled(vec!["session store".to_owned()]), 11_000.0);
		voice.hear(&SpeechEvent::Ended(None), 11_000.0);
		assert_eq!(voice.phase(), Phase::Draft, "what is being fixed is sent by hand");
		assert_eq!(voice.send(), sent("Rename the session store to login"));
	}

	#[test]
	fn picking_grows_beside_and_starts_over_elsewhere() {
		let mut voice = Voice::default();
		voice.draft("one two three four".to_owned());
		voice.pick(1);
		voice.pick(0);
		assert_eq!(voice.picked(), 0..2);
		voice.pick(3);
		assert_eq!(voice.picked(), 3..4);
		voice.pick(3);
		assert!(voice.picked().is_empty());
		voice.pick(1);
		voice.cut();
		assert_eq!(voice.send(), sent("one three four"));
	}

	#[test]
	fn the_words_it_may_have_been_keep_what_stands_around_them() {
		let mut voice = Voice::default();
		say(&mut voice, 0.0, &[&["Open the"], &["sweet", "suite"]]);
		voice.take_back();
		assert_eq!(voice.others(), ["Open the suite"]);
		voice.choose(0);
		assert_eq!(voice.others(), ["Open the sweet"]);
		assert_eq!(voice.send(), sent("Open the suite"));
	}

	#[test]
	fn canceling_drops_only_what_was_said_since() {
		let mut voice = Voice::default();
		voice.press(0.0);
		assert_eq!(voice.cancel(), Some(Do::Hush));
		assert_eq!(voice.phase(), Phase::Idle);
		say(&mut voice, 0.0, &[&["Run the tests"]]);
		voice.press(1100.0);
		voice.hear(&SpeechEvent::Listening, 1100.0);
		voice.hear(&SpeechEvent::Partial("no wait".to_owned()), 1200.0);
		voice.cancel();
		assert_eq!(voice.phase(), Phase::Draft);
		assert_eq!(voice.send(), sent("Run the tests"));
	}

	#[test]
	fn a_message_cut_short_is_not_sent() {
		let mut voice = Voice::default();
		voice.press(0.0);
		voice.hear(&SpeechEvent::Listening, 0.0);
		voice.hear(&SpeechEvent::Partial("Delete the".to_owned()), 500.0);
		// The app left the screen: the recognizer ended without being asked.
		assert_eq!(voice.hear(&SpeechEvent::Ended(None), 600.0), None);
		assert_eq!(voice.phase(), Phase::Draft);

		let failed = SpeechEvent::Ended(Some(SpeechError::Network));
		say(&mut voice, 1000.0, &[&["database"]]);
		voice.press(3000.0);
		voice.release(4000.0);
		assert_eq!(voice.hear(&failed, 4000.0), Some(Do::Unheard(Some(SpeechError::Network))));
		assert_eq!(voice.phase(), Phase::Draft, "what stood is kept");

		voice.discard();
		voice.press(5000.0);
		assert_eq!(voice.hear(&failed, 5000.0), Some(Do::Unheard(Some(SpeechError::Network))));
		assert_eq!(voice.phase(), Phase::Idle);
	}

	#[test]
	fn pressed_while_the_last_words_settle_they_stand_as_heard() {
		let mut voice = Voice::default();
		voice.press(0.0);
		voice.hear(&SpeechEvent::Listening, 0.0);
		voice.hear(&SpeechEvent::Partial("Run".to_owned()), 100.0);
		voice.release(1000.0);
		assert_eq!(voice.press(1100.0), Do::Listen);
		voice.hear(&SpeechEvent::Listening, 1200.0);
		voice.hear(&SpeechEvent::Partial("the tests".to_owned()), 1300.0);
		assert_eq!(voice.reads(), ["Run", "the tests", ""].map(str::to_owned));
	}

	#[test]
	fn a_microphone_that_never_opens_ends_it() {
		let mut voice = Voice::default();
		voice.press(0.0);
		voice.release(10.0);
		// The app left the screen before the recognizer was ready.
		assert_eq!(voice.hear(&SpeechEvent::Ended(None), 20.0), Some(Do::Unheard(None)));
		assert_eq!(voice.phase(), Phase::Idle);
	}

	#[test]
	fn held_it_is_a_draft_of_all_that_was_said() {
		let mut voice = Voice::default();
		voice.press(0.0);
		voice.hear(&SpeechEvent::Listening, 0.0);
		voice.hear(&SpeechEvent::Settled(vec!["Run the tests".to_owned()]), 500.0);
		voice.hear(&SpeechEvent::Partial("and commit".to_owned()), 900.0);
		assert_eq!(voice.hold(), Some(Do::Hush));
		assert_eq!(voice.phase(), Phase::Draft);
		assert_eq!(voice.hold(), None, "nothing listens any more");
		assert_eq!(voice.send(), sent("Run the tests and commit"));
	}

	#[test]
	fn words_are_what_the_script_sets_apart() {
		let mut voice = Voice::default();
		voice.draft("Fix src/main.rs, don't touch it".to_owned());
		assert_eq!(words(&voice.reads()[0]).len(), 5);
		assert_eq!([word(&voice, 1), word(&voice, 2)], ["src/main.rs,", "don't"]);
		// Chinese sets no spaces, and gets none when a word is said again.
		voice.draft("修复，测试".to_owned());
		assert_eq!([word(&voice, 1), word(&voice, 2)], ["复，", "测"]);
		voice.pick(2);
		voice.pick(3);
		voice.press(0.0);
		voice.hear(&SpeechEvent::Listening, 0.0);
		voice.hear(&SpeechEvent::Settled(vec!["提交".to_owned()]), 0.0);
		voice.release(1000.0);
		voice.hear(&SpeechEvent::Ended(None), 1000.0);
		assert_eq!(voice.send(), sent("修复，提交"));
		let text = "テストを実行してlogin画面を直す";
		let parts: Vec<&str> = words(text).into_iter().map(|word| &text[word]).collect();
		assert_eq!(parts, ["テストを", "実行して", "login", "画面を", "直す"]);
	}
}
