//! The camera on Android: camera2 through the NDK (`libcamera2ndk`), a
//! repeating preview request into an `AImageReader` whose listener turns
//! each latest YUV frame into a [`Frame`](crate::camera::Frame).
//!
//! The `CAMERA` permission goes through the activity over JNI
//! (`checkSelfPermission`, `requestPermissions`). `NativeActivity` never
//! hears the answer (`onRequestPermissionsResult`), so a thread watches:
//! granted once the permission is held; refused once the activity came back
//! from the system's dialog without it, or when no dialog paused it at all
//! (the user said not to ask again).

use std::{
	ffi::{CStr, c_int, c_void},
	ptr::{self, NonNull},
	sync::{
		OnceLock,
		atomic::{AtomicU64, Ordering},
	},
	thread,
	time::{Duration, Instant},
};

use jni::{
	Env, JavaVM, jni_sig, jni_str,
	objects::{JObject, JValue},
};
use ndk::{
	media::image_reader::{AcquireResult, Image, ImageFormat, ImageReader},
	native_window::NativeWindow,
};
use ndk_sys as ffi;
use stencil_thread::{Builder, Qos};

use crate::camera::{CameraConfig, CameraError, Frame, Planes};

#[link(name = "camera2ndk")]
unsafe extern "C" {}

/// The permission's name.
const PERMISSION: &str = "android.permission.CAMERA";
/// `PackageManager.FEATURE_CAMERA_ANY`: the device has a camera, or takes
/// one.
const FEATURE: &str = "android.hardware.camera.any";
/// The picture asked of the camera: 16:9, which every camera streams as
/// YUV.
const SIZE: (i32, i32) = (1280, 720);
/// How long the permission watch waits for the system's dialog to pause
/// the activity before taking the answer as no.
const NO_DIALOG: Duration = Duration::from_secs(2);
/// How long it waits for an answer at all.
const GIVE_UP: Duration = Duration::from_secs(120);

/// Times the activity paused and resumed ([`lifecycle`]).
static PAUSES: AtomicU64 = AtomicU64::new(0);
static RESUMES: AtomicU64 = AtomicU64::new(0);

/// The host's lifecycle, for the permission watch: the activity paused
/// (`true`) or resumed.
pub fn lifecycle(paused: bool) {
	let counter = if paused { &PAUSES } else { &RESUMES };
	counter.fetch_add(1, Ordering::AcqRel);
}

/// Runs `f` with this thread attached to the VM and the activity in hand.
fn with_activity<T>(
	f: impl FnOnce(&mut Env<'_>, &JObject<'_>) -> jni::errors::Result<T>,
) -> Result<T, String> {
	let app = super::activity().ok_or("no activity")?;
	// SAFETY: the activity's VM pointer stays valid for the process.
	let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
	vm.attach_current_thread(|env| {
		// SAFETY: a global reference the glue owns for the activity's life;
		// it is borrowed here, never deleted.
		let activity = unsafe { JObject::from_raw(env, app.activity_as_ptr().cast()) };
		f(env, &activity)
	})
	.map_err(|error: jni::errors::Error| error.to_string())
}

pub fn present() -> bool {
	static PRESENT: OnceLock<bool> = OnceLock::new();
	*PRESENT.get_or_init(|| {
		let found = with_activity(|env, activity| {
			let packages = env
				.call_method(
					activity,
					jni_str!("getPackageManager"),
					jni_sig!("()Landroid/content/pm/PackageManager;"),
					&[],
				)?
				.l()?;
			let name = env.new_string(FEATURE)?;
			env.call_method(
				&packages,
				jni_str!("hasSystemFeature"),
				jni_sig!("(Ljava/lang/String;)Z"),
				&[JValue::Object(&name)],
			)?
			.z()
		});
		found.unwrap_or_else(|error| {
			tracing::warn!(%error, "cannot tell whether the device has a camera");
			true
		})
	})
}

pub fn access() -> bool {
	let held = with_activity(|env, activity| {
		let name = env.new_string(PERMISSION)?;
		let state = env
			.call_method(
				activity,
				jni_str!("checkSelfPermission"),
				jni_sig!("(Ljava/lang/String;)I"),
				&[JValue::Object(&name)],
			)?
			.i()?;
		Ok(state == 0)
	});
	held.unwrap_or_else(|error| {
		tracing::warn!(%error, "cannot read the camera permission");
		false
	})
}

pub fn request_access(done: impl FnOnce(bool) + Send + 'static) {
	if access() {
		done(true);
		return;
	}
	let (pauses, resumes) = (PAUSES.load(Ordering::Acquire), RESUMES.load(Ordering::Acquire));
	let asked = with_activity(|env, activity| {
		let name = env.new_string(PERMISSION)?;
		let names = env.new_object_array(1, jni_str!("java/lang/String"), &name)?;
		env.call_method(
			activity,
			jni_str!("requestPermissions"),
			jni_sig!("([Ljava/lang/String;I)V"),
			&[JValue::Object(&names), JValue::Int(1)],
		)?;
		Ok(())
	});
	if let Err(error) = asked {
		tracing::warn!(%error, "cannot ask for the camera permission");
		done(false);
		return;
	}
	let watch = Builder::new("camera-permission", Qos::User).spawn(move || {
		let start = Instant::now();
		let answer = loop {
			thread::sleep(Duration::from_millis(200));
			if access() {
				break true;
			}
			let paused = PAUSES.load(Ordering::Acquire) > pauses;
			let back = RESUMES.load(Ordering::Acquire) > resumes;
			if back || (!paused && start.elapsed() > NO_DIALOG) || start.elapsed() > GIVE_UP {
				// Once back, the grant may land a beat after the resume.
				thread::sleep(Duration::from_millis(300));
				break access();
			}
		};
		tracing::info!(granted = answer, "camera permission answered");
		done(answer);
	});
	if let Err(error) = watch {
		tracing::warn!(%error, "cannot watch for the camera permission");
	}
}

/// The display's rotation from its natural orientation, in degrees.
fn display_rotation() -> u32 {
	let quarter = with_activity(|env, activity| {
		let manager = env
			.call_method(
				activity,
				jni_str!("getWindowManager"),
				jni_sig!("()Landroid/view/WindowManager;"),
				&[],
			)?
			.l()?;
		let display = env
			.call_method(
				&manager,
				jni_str!("getDefaultDisplay"),
				jni_sig!("()Landroid/view/Display;"),
				&[],
			)?
			.l()?;
		env.call_method(&display, jni_str!("getRotation"), jni_sig!("()I"), &[])?
			.i()
	});
	quarter.map_or_default(|q| u32::try_from(q.rem_euclid(4)).unwrap_or(0) * 90)
}

/// A running camera: the NDK objects in the order they were made, undone
/// in reverse on drop.
pub struct Camera {
	manager:           NonNull<ffi::ACameraManager>,
	device:            *mut ffi::ACameraDevice,
	container:         *mut ffi::ACaptureSessionOutputContainer,
	output:            *mut ffi::ACaptureSessionOutput,
	target:            *mut ffi::ACameraOutputTarget,
	request:           *mut ffi::ACaptureRequest,
	session:           *mut ffi::ACameraCaptureSession,
	/// The frames' reader, after everything that feeds it.
	reader:            Option<ImageReader>,
	/// The reader's window, which the camera draws into.
	window:            Option<NativeWindow>,
	/// What the device's callbacks point at.
	device_callbacks:  Box<ffi::ACameraDevice_StateCallbacks>,
	/// What the session's callbacks point at.
	session_callbacks: Box<ffi::ACameraCaptureSession_stateCallbacks>,
}

#[expect(
	clippy::non_send_fields_in_send_ty,
	reason = "AImageReader and ANativeWindow are thread-safe NDK objects"
)]
// SAFETY: the NDK's camera, image reader and window objects may be used
// and freed from any thread.
unsafe impl Send for Camera {}

impl Drop for Camera {
	fn drop(&mut self) {
		// SAFETY: each pointer came from its constructor and is freed once,
		// the session before the device it captures from.
		unsafe {
			if !self.session.is_null() {
				ffi::ACameraCaptureSession_stopRepeating(self.session);
				ffi::ACameraCaptureSession_close(self.session);
			}
			if !self.request.is_null() {
				ffi::ACaptureRequest_free(self.request);
			}
			if !self.target.is_null() {
				ffi::ACameraOutputTarget_free(self.target);
			}
			if !self.container.is_null() {
				ffi::ACaptureSessionOutputContainer_free(self.container);
			}
			if !self.output.is_null() {
				ffi::ACaptureSessionOutput_free(self.output);
			}
			if !self.device.is_null() {
				ffi::ACameraDevice_close(self.device);
			}
		}
		self.reader = None;
		self.window = None;
		// SAFETY: made by `ACameraManager_create`; its devices are closed.
		unsafe { ffi::ACameraManager_delete(self.manager.as_ptr()) };
		tracing::info!("camera stopped");
	}
}

/// `status` as a result, naming the call that returned it.
fn check(status: ffi::camera_status_t, call: &str) -> Result<(), CameraError> {
	if status == ffi::camera_status_t::ACAMERA_OK {
		return Ok(());
	}
	if status == ffi::camera_status_t::ACAMERA_ERROR_PERMISSION_DENIED {
		return Err(CameraError::Denied);
	}
	Err(CameraError::Failed(format!("{call} failed ({})", status.0)))
}

/// The camera to use and how its sensor is turned: the first back one,
/// else the first one.
fn pick(manager: *mut ffi::ACameraManager) -> Result<(String, u32), CameraError> {
	let mut list = ptr::null_mut();
	check(
		// SAFETY: `manager` is live and `list` is written on success.
		unsafe { ffi::ACameraManager_getCameraIdList(manager, &raw mut list) },
		"listing cameras",
	)?;
	// SAFETY: a successful call wrote a list of `numCameras` C strings.
	let ids: Vec<String> = unsafe {
		let ids = (0..(*list).numCameras as usize)
			.map(|i| {
				CStr::from_ptr(*(*list).cameraIds.add(i))
					.to_string_lossy()
					.into_owned()
			})
			.collect();
		ffi::ACameraManager_deleteCameraIdList(list);
		ids
	};
	let mut first = None;
	for id in ids {
		let Ok(c_id) = std::ffi::CString::new(id.clone()) else {
			continue;
		};
		let mut meta = ptr::null_mut();
		// SAFETY: as above; `meta` is freed below.
		let status = unsafe {
			ffi::ACameraManager_getCameraCharacteristics(manager, c_id.as_ptr(), &raw mut meta)
		};
		if status != ffi::camera_status_t::ACAMERA_OK {
			continue;
		}
		// SAFETY: `meta` is live until freed; entries are read before.
		let (back, orientation) = unsafe {
			let facing =
				entry(meta, ffi::acamera_metadata_tag::ACAMERA_LENS_FACING.0).map(|e| *e.data.u8_);
			let orientation = entry(meta, ffi::acamera_metadata_tag::ACAMERA_SENSOR_ORIENTATION.0)
				.map_or_default(|e| *e.data.i32_);
			ffi::ACameraMetadata_free(meta);
			let back = facing
				== Some(
					ffi::acamera_metadata_enum_acamera_lens_facing::ACAMERA_LENS_FACING_BACK.0 as u8,
				);
			(back, u32::try_from(orientation.rem_euclid(360)).unwrap_or(0))
		};
		if back {
			return Ok((id, orientation));
		}
		first.get_or_insert((id, orientation));
	}
	first.ok_or(CameraError::NoCamera)
}

/// Entry `tag` of `meta`, when it has one with a value.
///
/// # Safety
/// `meta` must be live; the entry's data lives as long as it.
unsafe fn entry(
	meta: *const ffi::ACameraMetadata,
	tag: u32,
) -> Option<ffi::ACameraMetadata_const_entry> {
	let mut entry = std::mem::MaybeUninit::<ffi::ACameraMetadata_const_entry>::zeroed();
	// SAFETY: the caller keeps `meta` live; `entry` is written on success.
	let status = unsafe { ffi::ACameraMetadata_getConstEntry(meta, tag, entry.as_mut_ptr()) };
	// SAFETY: zeroed is a valid (empty) entry, and success filled it in.
	let entry = unsafe { entry.assume_init() };
	(status == ffi::camera_status_t::ACAMERA_OK && entry.count > 0).then_some(entry)
}

pub fn open(
	config: CameraConfig,
	mut sink: impl FnMut(Frame) + Send + 'static,
) -> Result<Camera, CameraError> {
	if !access() {
		return Err(CameraError::Denied);
	}
	// SAFETY: no arguments; null only when the service is missing.
	let manager =
		NonNull::new(unsafe { ffi::ACameraManager_create() }).ok_or(CameraError::NoCamera)?;
	let mut camera = Camera {
		manager,
		device: ptr::null_mut(),
		container: ptr::null_mut(),
		output: ptr::null_mut(),
		target: ptr::null_mut(),
		request: ptr::null_mut(),
		session: ptr::null_mut(),
		reader: None,
		window: None,
		device_callbacks: Box::new(ffi::ACameraDevice_StateCallbacks {
			context:        ptr::null_mut(),
			onDisconnected: Some(disconnected),
			onError:        Some(device_error),
		}),
		session_callbacks: Box::new(ffi::ACameraCaptureSession_stateCallbacks {
			context:  ptr::null_mut(),
			onClosed: Some(session_state),
			onReady:  Some(session_state),
			onActive: Some(session_state),
		}),
	};
	let (id, sensor) = pick(manager.as_ptr())?;
	let rotation = (sensor + 360 - display_rotation()) % 360;
	tracing::info!(id, sensor, rotation, "starting the camera");

	let mut reader = ImageReader::new(SIZE.0, SIZE.1, ImageFormat::YUV_420_888, 2)
		.map_err(|e| CameraError::Failed(format!("image reader: {e}")))?;
	reader
		.set_image_listener(Box::new(move |reader: &ImageReader| {
			let got = reader.acquire_latest_image();
			let Ok(AcquireResult::Image(image)) = got else {
				return;
			};
			let frame = convert(&image, rotation, config);
			drop(image);
			if let Some(frame) = frame {
				sink(frame);
			}
		}))
		.map_err(|e| CameraError::Failed(format!("image listener: {e}")))?;
	let window = reader
		.window()
		.map_err(|e| CameraError::Failed(format!("reader window: {e}")))?;
	let window_ptr = window.ptr().as_ptr();
	camera.reader = Some(reader);
	camera.window = Some(window);

	let c_id = std::ffi::CString::new(id).map_err(|e| CameraError::Failed(e.to_string()))?;
	// SAFETY: every pointer is live or written on success; the callbacks
	// and the window outlive the device and session (fields of `camera`,
	// whose Drop closes those first).
	unsafe {
		let callbacks = &raw mut *camera.device_callbacks;
		check(
			ffi::ACameraManager_openCamera(
				manager.as_ptr(),
				c_id.as_ptr(),
				callbacks,
				&raw mut camera.device,
			),
			"opening the camera",
		)?;
		check(
			ffi::ACaptureSessionOutputContainer_create(&raw mut camera.container),
			"output container",
		)?;
		check(
			ffi::ACaptureSessionOutput_create(window_ptr, &raw mut camera.output),
			"session output",
		)?;
		check(
			ffi::ACaptureSessionOutputContainer_add(camera.container, camera.output),
			"adding the output",
		)?;
		check(
			ffi::ACameraDevice_createCaptureSession(
				camera.device,
				camera.container,
				&raw const *camera.session_callbacks,
				&raw mut camera.session,
			),
			"capture session",
		)?;
		check(
			ffi::ACameraDevice_createCaptureRequest(
				camera.device,
				ffi::ACameraDevice_request_template::TEMPLATE_PREVIEW,
				&raw mut camera.request,
			),
			"capture request",
		)?;
		check(ffi::ACameraOutputTarget_create(window_ptr, &raw mut camera.target), "output target")?;
		check(ffi::ACaptureRequest_addTarget(camera.request, camera.target), "request target")?;
		let focus = ffi::acamera_metadata_enum_acamera_control_af_mode::ACAMERA_CONTROL_AF_MODE_CONTINUOUS_PICTURE.0 as u8;
		let _ = ffi::ACaptureRequest_setEntry_u8(
			camera.request,
			ffi::acamera_metadata_tag::ACAMERA_CONTROL_AF_MODE.0,
			1,
			&raw const focus,
		);
		let mut requests = [camera.request];
		check(
			ffi::ACameraCaptureSession_setRepeatingRequest(
				camera.session,
				ptr::null_mut(),
				1,
				requests.as_mut_ptr(),
				ptr::null_mut(),
			),
			"repeating request",
		)?;
	}
	Ok(camera)
}

/// `image`'s planes as an upright frame `config` describes; `None` when it
/// lacks them.
fn convert(image: &Image, rotation: u32, config: CameraConfig) -> Option<crate::camera::Frame> {
	let dim = |v: ndk::media_error::Result<i32>| v.ok().and_then(|v| u32::try_from(v).ok());
	let stride = |v: ndk::media_error::Result<i32>| v.ok().and_then(|v| usize::try_from(v).ok());
	let planes = Planes {
		width:    dim(image.width())?,
		height:   dim(image.height())?,
		y:        image.plane_data(0).ok()?,
		y_row:    stride(image.plane_row_stride(0))?,
		u:        image.plane_data(1).ok()?,
		v:        image.plane_data(2).ok()?,
		uv_row:   stride(image.plane_row_stride(1))?,
		uv_pixel: stride(image.plane_pixel_stride(1))?,
	};
	Some(crate::camera::frame(&planes, rotation, config))
}

unsafe extern "C" fn disconnected(_context: *mut c_void, _device: *mut ffi::ACameraDevice) {
	tracing::warn!("camera disconnected");
}

unsafe extern "C" fn device_error(
	_context: *mut c_void,
	_device: *mut ffi::ACameraDevice,
	error: c_int,
) {
	tracing::warn!(error, "camera error");
}

const unsafe extern "C" fn session_state(
	_context: *mut c_void,
	_session: *mut ffi::ACameraCaptureSession,
) {
}
