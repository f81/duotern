//! Speech to text on Android: the recognizer app the user chose, else the
//! one installed, through `android.speech.SpeechRecognizer`. The activity's
//! Java side (`SpeechInput`) drives it on the UI thread and hands what it
//! hears over (`nativeSpeech`); the native loop delivers it as
//! [`Event::Speech`](crate::Event::Speech).

use std::{
	ffi::c_void,
	sync::{
		OnceLock,
		atomic::{AtomicI32, Ordering},
	},
};

use android_activity::{AndroidApp, AndroidAppWaker};
use jni::{
	EnvUnowned, JavaVM, NativeMethod,
	errors::ThrowRuntimeExAndDefault,
	jni_sig, jni_str,
	objects::{JClass, JObject, JObjectArray, JString, JValue},
	sys::jint,
};

use super::ime::on_ui_thread;
use crate::{Listen, SpeechAccess, SpeechError, SpeechEvent};

/// Which session an event belongs to: [`listen`] numbers them, and Java hands
/// the number back with everything it hears.
type Session = jint;

/// The number of the newest session, the only one whose events are delivered.
static SESSION: AtomicI32 = AtomicI32::new(0);

/// Java callbacks only enqueue what was heard, with the session it was heard
/// in; the native loop delivers it.
struct Bridge {
	heard: flume::Sender<(Session, SpeechEvent)>,
	wake:  AndroidAppWaker,
}

static BRIDGE: OnceLock<Bridge> = OnceLock::new();

/// What the recognizer hears.
pub(super) struct Speech {
	heard: flume::Receiver<(Session, SpeechEvent)>,
}

impl Speech {
	/// Registers the native callback on the activity subclass the APK loads.
	pub fn new(activity: &AndroidApp) -> jni::errors::Result<Self> {
		let (sender, heard) = flume::unbounded();
		// SAFETY: the activity owns the VM for the process's lifetime.
		let vm = unsafe { JavaVM::from_raw(activity.vm_as_ptr().cast()) };
		vm.attach_current_thread(|env| -> jni::errors::Result<()> {
			// SAFETY: the activity glue owns this global reference; this
			// borrow neither deletes it nor escapes the attachment.
			let object = unsafe { JObject::from_raw(env, activity.activity_as_ptr().cast()) };
			let class = env.get_object_class(&object)?;
			// SAFETY: this static StencilActivity method has the declared JNI
			// argument and return types.
			unsafe {
				env.register_native_methods(class, &[NativeMethod::from_raw_parts(
					jni_str!("nativeSpeech"),
					jni_str!("(II[Ljava/lang/String;I)V"),
					native_speech as *mut c_void,
				)])?;
			}
			Ok(())
		})?;
		assert!(
			BRIDGE
				.set(Bridge { heard: sender, wake: activity.create_waker() })
				.is_ok(),
			"only one NativeActivity may listen"
		);
		Ok(Self { heard })
	}

	/// The next thing the newest session heard; what an older one left in the
	/// queue is dropped, whenever it got there.
	pub fn next(&self) -> Option<SpeechEvent> {
		while let Ok((session, event)) = self.heard.try_recv() {
			if session == SESSION.load(Ordering::Acquire) {
				return Some(event);
			}
		}
		None
	}
}

/// Whether the device can listen, or what is missing.
pub(super) fn access() -> SpeechAccess {
	let access = super::storage::with_activity(|env, activity| {
		env.call_method(activity, jni_str!("speechAccess"), jni_sig!("()I"), &[])?
			.i()
	});
	match access {
		Ok(0) => SpeechAccess::Ready,
		Ok(1) => SpeechAccess::NoRecognizer,
		Ok(2) => SpeechAccess::Microphone,
		Ok(3) => SpeechAccess::RecognizerMicrophone,
		Ok(_) => SpeechAccess::Unsupported,
		Err(error) => {
			tracing::warn!(%error, "cannot ask for a speech recognizer");
			SpeechAccess::Unsupported
		},
	}
}

/// Asks the user for what [`access`] says is missing.
pub(super) fn request(activity: &AndroidApp) {
	on_ui_thread(activity, "ask for speech recognition", |env, activity| {
		env.call_method(activity, jni_str!("requestSpeech"), jni_sig!("()V"), &[])?;
		Ok(())
	});
}

/// Starts listening in a new session: one under way ends unheard, and
/// nothing it said or still says is delivered.
pub(super) fn listen(activity: &AndroidApp, listen: &Listen) {
	let Listen { language, phrases } = listen.clone();
	// Before Java hears of the session, so that none of its events can
	// precede the number that lets them through.
	let session = SESSION.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
	on_ui_thread(activity, "listen", move |env, activity| {
		let language: JObject<'_> = match &language {
			Some(language) => env.new_string(language)?.into(),
			None => JObject::null(),
		};
		let length = i32::try_from(phrases.len()).unwrap_or(i32::MAX);
		let array = env.new_object_array(length, jni_str!("java/lang/String"), JObject::null())?;
		for (index, phrase) in phrases.iter().enumerate() {
			let phrase = env.new_string(phrase)?;
			array.set_element(env, index, &phrase)?;
		}
		env.call_method(
			activity,
			jni_str!("listen"),
			jni_sig!("(ILjava/lang/String;[Ljava/lang/String;)V"),
			&[JValue::Int(session), JValue::Object(&language), JValue::Object(&array)],
		)?;
		Ok(())
	});
}

/// Ends listening: with `keep` what was said so far still settles, without
/// it is dropped.
pub(super) fn stop(activity: &AndroidApp, keep: bool) {
	on_ui_thread(activity, "stop listening", move |env, activity| {
		env.call_method(activity, jni_str!("stopListening"), jni_sig!("(Z)V"), &[JValue::Bool(
			keep,
		)])?;
		Ok(())
	});
}

/// `SpeechRecognizer.ERROR_*` as this crate's.
fn error(code: i32) -> SpeechError {
	match code {
		1 | 2 => SpeechError::Network,
		9 => SpeechError::Access,
		12 | 13 => SpeechError::Language,
		code => SpeechError::Failed(
			match code {
				3 => "ERROR_AUDIO",
				4 => "ERROR_SERVER",
				5 => "ERROR_CLIENT",
				8 => "ERROR_RECOGNIZER_BUSY",
				10 => "ERROR_TOO_MANY_REQUESTS",
				11 => "ERROR_SERVER_DISCONNECTED",
				code => return SpeechError::Failed(code.to_string()),
			}
			.to_owned(),
		),
	}
}

/// Called only by StencilActivity.nativeSpeech on its UI thread: `session`
/// the one [`listen`] numbered that heard it, `kind` as `SpeechInput` numbers
/// them, `texts` heard, and `value` the level (0–100) or the error that ended
/// it (0: none).
extern "system" fn native_speech<'local>(
	mut env: EnvUnowned<'local>,
	_class: JClass<'local>,
	session: Session,
	kind: jint,
	texts: JObjectArray<'local, JString<'local>>,
	value: jint,
) {
	env.with_env(|env| -> jni::errors::Result<()> {
		let Some(bridge) = BRIDGE.get() else {
			return Ok(());
		};
		let mut heard = Vec::new();
		if !texts.is_null() {
			for at in 0..texts.len(env)? {
				let text = texts.get_element(env, at)?;
				heard.push(text.mutf8_chars(env)?.to_str().into_owned());
			}
		}
		let event = match kind {
			0 => SpeechEvent::Listening,
			1 => SpeechEvent::Level(u8::try_from(value.clamp(0, 100)).unwrap_or_default()),
			2 => SpeechEvent::Partial(heard.swap_remove(0)),
			3 => SpeechEvent::Settled(heard),
			_ => SpeechEvent::Ended((value != 0).then(|| error(value))),
		};
		if bridge.heard.send((session, event)).is_ok() {
			bridge.wake.wake();
		}
		Ok(())
	})
	.resolve::<ThrowRuntimeExAndDefault>();
}
