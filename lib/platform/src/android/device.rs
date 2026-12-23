//! What the user calls the device, and the Android it runs.

use jni::{
	Env, jni_sig, jni_str,
	objects::{JObject, JString, JValue},
};

use super::storage::with_activity;

/// The name the user gave the device in Settings (`Settings.Global`'s
/// `device_name`), else its model (`Build.MODEL`); `None` when neither can
/// be read.
pub fn name() -> Option<String> {
	let read = with_activity(|env, activity| {
		let resolver = env
			.call_method(
				activity,
				jni_str!("getContentResolver"),
				jni_sig!("()Landroid/content/ContentResolver;"),
				&[],
			)?
			.l()?;
		let key = env.new_string("device_name")?;
		let given = env
			.call_static_method(
				jni_str!("android/provider/Settings$Global"),
				jni_str!("getString"),
				jni_sig!("(Landroid/content/ContentResolver;Ljava/lang/String;)Ljava/lang/String;"),
				&[JValue::Object(&resolver), JValue::Object(&key)],
			)?
			.l()?;
		if let Some(given) = string(env, given)?.filter(|name| !name.trim().is_empty()) {
			return Ok(Some(given));
		}
		let model = env
			.get_static_field(
				jni_str!("android/os/Build"),
				jni_str!("MODEL"),
				jni_sig!("Ljava/lang/String;"),
			)?
			.l()?;
		string(env, model)
	});
	read.unwrap_or_else(|error| {
		tracing::warn!(%error, "cannot read the device's name");
		None
	})
}

/// The Android release the device runs (`Build.VERSION.RELEASE`, "16");
/// `None` when it cannot be read.
pub fn release() -> Option<String> {
	let read = with_activity(|env, _| {
		let release = env
			.get_static_field(
				jni_str!("android/os/Build$VERSION"),
				jni_str!("RELEASE"),
				jni_sig!("Ljava/lang/String;"),
			)?
			.l()?;
		string(env, release)
	});
	read.unwrap_or_else(|error| {
		tracing::warn!(%error, "cannot read the Android release");
		None
	})
}

/// A nullable Java String as text.
fn string(env: &Env<'_>, value: JObject<'_>) -> jni::errors::Result<Option<String>> {
	if value.is_null() {
		return Ok(None);
	}
	let value = env.cast_local::<JString>(value)?;
	value.try_to_string(env).map(Some)
}
