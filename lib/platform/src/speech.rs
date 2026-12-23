//! Speech to text by the system's own recognizer, on the device's
//! microphone: `Host::listen` starts it and what it hears arrives as
//! [`Event::Speech`](crate::Event::Speech). Only the Android host has one
//! (`android.speech`); elsewhere [`SpeechAccess::Unsupported`].

/// What to listen for (`Host::listen`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listen {
	/// The language spoken (BCP 47, `en-US`); `None`: the recognizer's own
	/// choice, the user's language.
	pub language: Option<String>,
	/// Names and terms likely to be said, which the recognizer prefers over
	/// words that sound alike where it can (Android 13).
	pub phrases:  Vec<String>,
}

/// What became of listening ([`Event::Speech`](crate::Event::Speech)).
///
/// One `Host::listen` answers with [`Listening`](Self::Listening), then any
/// number of the others, then [`Ended`](Self::Ended) once. A pause in the
/// speech does not end it: the words so far settle and listening goes on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpeechEvent {
	/// The microphone is open: what is said from now on is heard.
	Listening,
	/// How loud the microphone hears it, `0..=100`.
	Level(u8),
	/// The words heard since the last [`Settled`](Self::Settled) stretch;
	/// each replaces the one before and may still change.
	Partial(String),
	/// A stretch of speech is final: what may have been said, likeliest
	/// first (at least one).
	Settled(Vec<String>),
	/// Listening ended, everything heard having settled; with an error, why
	/// it ended early.
	Ended(Option<SpeechError>),
}

/// Why listening ended early.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpeechError {
	/// The recognizer needs a network it did not get.
	Network,
	/// The recognizer does not know the language, or has not downloaded it.
	Language,
	/// Not set up: see `Host::speech_access`.
	Access,
	/// The recognizer failed, in its own terms.
	Failed(String),
}

/// Whether the device can listen (`Host::speech_access`), or what is
/// missing, which `Host::request_speech` asks the user for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpeechAccess {
	/// This system has no recognizer apps can use.
	#[default]
	Unsupported,
	/// It can listen.
	Ready,
	/// No recognizer app is installed.
	NoRecognizer,
	/// The app may not use the microphone.
	Microphone,
	/// The recognizer app may not use the microphone.
	RecognizerMicrophone,
}
