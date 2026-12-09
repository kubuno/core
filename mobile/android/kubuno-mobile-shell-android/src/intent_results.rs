//! The Android file picker and camera: an Intent started with `startActivityForResult` whose result `KubunoActivity`
//! (the Java glue, `java/com/kubuno/mobile/KubunoActivity.java`) keeps for us. [`poll_results`] reads it when the
//! activity resumes (the system delivers `onActivityResult` before `onResume`) and completes the pending request.
//!
//! * **Picker**: `ACTION_OPEN_DOCUMENT` (no storage permission needed). Each returned `content://` URI becomes a
//!   [`PickedFile`] whose bytes are read through a file descriptor opened with `ContentResolver.openFileDescriptor`
//!   (name and size from the `OpenableColumns`, type from `getType`).
//! * **Camera**: `ACTION_IMAGE_CAPTURE` / `ACTION_VIDEO_CAPTURE` writing to a MediaStore row this code inserts
//!   (`Pictures/Kubuno`, `Movies/Kubuno`) and hands to the camera app as `EXTRA_OUTPUT`. This needs neither a
//!   `FileProvider` (no extra manifest entry, no androidx) nor a storage permission on Android 10+; the shot stays in
//!   the user's gallery like any camera photo, and an abandoned capture's empty row is deleted. Android 9 and older
//!   would need the legacy storage permission: the camera is reported unavailable there.
//!
//! Without the glue (a module whose manifest still names the plain `NativeActivity`) both services stay
//! `Unsupported`, with a message saying what to declare.

use std::fs::File;
use std::os::fd::FromRawFd;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use jni::objects::{JObject, JString, JValue};
use jni::{jni_sig, jni_str, Env};
use kubuno_mobile_platform::camera::{capture_name, Camera, CaptureDone, CaptureKind};
use kubuno_mobile_platform::picker::{mime_from_name, FilePicker, FileSource, PickDone, PickRequest, PickedFile};
use kubuno_mobile_platform::PlatformError;

use crate::jni_util::with_activity;

/// The Java glue class every module's manifest must declare as its activity.
pub const GLUE_CLASS: &str = "com.kubuno.mobile.KubunoActivity";
const REQ_PICK: i32 = 0x4B01;
const REQ_CAPTURE: i32 = 0x4B02;
/// `Activity.RESULT_OK`.
const RESULT_OK: i32 = -1;
/// `Intent.FLAG_GRANT_READ_URI_PERMISSION | FLAG_GRANT_WRITE_URI_PERMISSION`.
const FLAGS_GRANT_RW: i32 = 3;

/// The request in flight (at most one: the system UI is modal).
enum Pending {
    Pick(PickDone),
    Capture { uri: Option<String>, done: CaptureDone },
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

fn pending() -> std::sync::MutexGuard<'static, Option<Pending>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the running activity is (a subclass of) [`GLUE_CLASS`] and, if so, the device's API level.
pub fn glue_sdk() -> Option<i32> {
    with_activity(|env, activity| {
        let mut class: JObject = env.get_object_class(activity)?.into();
        loop {
            let name = env.call_method(&class, jni_str!("getName"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
            if env.cast_local::<JString>(name)?.try_to_string(env)? == GLUE_CLASS {
                return env.get_static_field(jni_str!("android/os/Build$VERSION"), jni_str!("SDK_INT"), jni_sig!("I"))?.i().map(Some);
            }
            let parent = env.call_method(&class, jni_str!("getSuperclass"), jni_sig!("()Ljava/lang/Class;"), &[])?.l()?;
            if parent.is_null() {
                return Ok(None);
            }
            class = parent;
        }
    })
    .ok()
    .flatten()
}

pub struct AndroidPicker;

impl FilePicker for AndroidPicker {
    fn pick(&self, request: PickRequest, done: PickDone) {
        if !reserve(Pending::Pick(done)) {
            return;
        }
        if let Err(e) = start_pick(&request) {
            if let Some(Pending::Pick(done)) = pending().take() {
                done(Err(e));
            }
        }
    }
}

pub struct AndroidCamera;

impl Camera for AndroidCamera {
    fn capture(&self, kind: CaptureKind, done: CaptureDone) {
        if !reserve(Pending::Capture { uri: None, done }) {
            return;
        }
        match start_capture(kind) {
            Ok(uri) => {
                if let Some(Pending::Capture { uri: slot, .. }) = pending().as_mut() {
                    *slot = Some(uri);
                }
            }
            Err(e) => {
                if let Some(Pending::Capture { done, .. }) = pending().take() {
                    done(Err(e));
                }
            }
        }
    }
}

/// Store `request` as the one in flight; when another is already open, fail `request` and return `false`.
fn reserve(request: Pending) -> bool {
    let mut slot = pending();
    if slot.is_some() {
        drop(slot);
        let busy = PlatformError::Failed("another picker or camera is already open".into());
        match request {
            Pending::Pick(done) => done(Err(busy)),
            Pending::Capture { done, .. } => done(Err(busy)),
        }
        return false;
    }
    *slot = Some(request);
    true
}

fn new_intent<'l>(env: &mut Env<'l>, action: &str) -> jni::errors::Result<JObject<'l>> {
    let action = env.new_string(action)?;
    env.new_object(jni_str!("android/content/Intent"), jni_sig!("(Ljava/lang/String;)V"), &[(&action).into()])
}

fn start_for_result(env: &mut Env, activity: &JObject, intent: &JObject, request: i32) -> jni::errors::Result<()> {
    env.call_method(activity, jni_str!("startActivityForResult"), jni_sig!("(Landroid/content/Intent;I)V"), &[intent.into(), JValue::Int(request)])?;
    Ok(())
}

fn start_pick(request: &PickRequest) -> Result<(), PlatformError> {
    let patterns = request.kind.mime_patterns();
    with_activity(|env, activity| {
        let intent = new_intent(env, "android.intent.action.OPEN_DOCUMENT")?;
        let category = env.new_string("android.intent.category.OPENABLE")?;
        env.call_method(&intent, jni_str!("addCategory"), jni_sig!("(Ljava/lang/String;)Landroid/content/Intent;"), &[(&category).into()])?;
        // One pattern is the intent's type; several are listed in EXTRA_MIME_TYPES under the catch-all type.
        let ty = env.new_string(if patterns.len() == 1 { patterns[0].as_str() } else { "*/*" })?;
        env.call_method(&intent, jni_str!("setType"), jni_sig!("(Ljava/lang/String;)Landroid/content/Intent;"), &[(&ty).into()])?;
        if patterns.len() > 1 {
            let first = env.new_string(&patterns[0])?;
            let list = env.new_object_array(patterns.len() as i32, jni_str!("java/lang/String"), &first)?;
            for (i, p) in patterns.iter().enumerate().skip(1) {
                let s = env.new_string(p)?;
                list.set_element(env, i, &s)?;
            }
            let key = env.new_string("android.intent.extra.MIME_TYPES")?;
            env.call_method(
                &intent,
                jni_str!("putExtra"),
                jni_sig!("(Ljava/lang/String;[Ljava/lang/String;)Landroid/content/Intent;"),
                &[(&key).into(), (&list).into()],
            )?;
        }
        let key = env.new_string("android.intent.extra.ALLOW_MULTIPLE")?;
        env.call_method(
            &intent,
            jni_str!("putExtra"),
            jni_sig!("(Ljava/lang/String;Z)Landroid/content/Intent;"),
            &[(&key).into(), JValue::Bool(request.multiple)],
        )?;
        start_for_result(env, activity, &intent, REQ_PICK)
    })
}

fn resolver<'l>(env: &mut Env<'l>, activity: &JObject) -> jni::errors::Result<JObject<'l>> {
    env.call_method(activity, jni_str!("getContentResolver"), jni_sig!("()Landroid/content/ContentResolver;"), &[])?.l()
}

fn put_string(env: &mut Env, values: &JObject, key: &str, value: &str) -> jni::errors::Result<()> {
    let key = env.new_string(key)?;
    let value = env.new_string(value)?;
    env.call_method(values, jni_str!("put"), jni_sig!("(Ljava/lang/String;Ljava/lang/String;)V"), &[(&key).into(), (&value).into()])?;
    Ok(())
}

fn uri_string(env: &mut Env, uri: &JObject) -> jni::errors::Result<String> {
    let s = env.call_method(uri, jni_str!("toString"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
    env.cast_local::<JString>(s)?.try_to_string(env)
}

fn parse_uri<'l>(env: &mut Env<'l>, uri: &str) -> jni::errors::Result<JObject<'l>> {
    let s = env.new_string(uri)?;
    env.call_static_method(jni_str!("android/net/Uri"), jni_str!("parse"), jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"), &[(&s).into()])?.l()
}

/// Insert the MediaStore row the camera app writes to, start the camera on it and return the row's URI. The outer
/// `Result` is a JNI failure, the inner one a refusal (Android 9 and older).
fn start_capture(kind: CaptureKind) -> Result<String, PlatformError> {
    let unix_secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let name = capture_name(kind, unix_secs).replace(".mov", ".mp4");
    with_activity(|env, activity| {
        let sdk = env.get_static_field(jni_str!("android/os/Build$VERSION"), jni_str!("SDK_INT"), jni_sig!("I"))?.i()?;
        if sdk < 29 {
            return Ok(Err(PlatformError::Unsupported("the camera needs Android 10 or newer")));
        }
        let (mime, folder, action) = match kind {
            CaptureKind::Photo => ("image/jpeg", "Pictures/Kubuno", "android.media.action.IMAGE_CAPTURE"),
            CaptureKind::Video => ("video/mp4", "Movies/Kubuno", "android.media.action.VIDEO_CAPTURE"),
        };
        let resolver = resolver(env, activity)?;
        let values = env.new_object(jni_str!("android/content/ContentValues"), jni_sig!("()V"), &[])?;
        put_string(env, &values, "_display_name", &name)?;
        put_string(env, &values, "mime_type", mime)?;
        put_string(env, &values, "relative_path", folder)?;
        let collection = match kind {
            CaptureKind::Photo => env.get_static_field(jni_str!("android/provider/MediaStore$Images$Media"), jni_str!("EXTERNAL_CONTENT_URI"), jni_sig!("Landroid/net/Uri;"))?,
            CaptureKind::Video => env.get_static_field(jni_str!("android/provider/MediaStore$Video$Media"), jni_str!("EXTERNAL_CONTENT_URI"), jni_sig!("Landroid/net/Uri;"))?,
        }
        .l()?;
        let uri = env
            .call_method(
                &resolver,
                jni_str!("insert"),
                jni_sig!("(Landroid/net/Uri;Landroid/content/ContentValues;)Landroid/net/Uri;"),
                &[(&collection).into(), (&values).into()],
            )?
            .l()?;
        if uri.is_null() {
            return Ok(Err(PlatformError::Failed("cannot create the capture file".into())));
        }
        let intent = new_intent(env, action)?;
        let key = env.new_string("output")?;
        env.call_method(
            &intent,
            jni_str!("putExtra"),
            jni_sig!("(Ljava/lang/String;Landroid/os/Parcelable;)Landroid/content/Intent;"),
            &[(&key).into(), (&uri).into()],
        )?;
        env.call_method(&intent, jni_str!("addFlags"), jni_sig!("(I)Landroid/content/Intent;"), &[JValue::Int(FLAGS_GRANT_RW)])?;
        if let Err(e) = start_for_result(env, activity, &intent, REQ_CAPTURE) {
            // No camera app (or it refused): do not leave the empty row behind.
            if env.exception_check() {
                env.exception_clear();
            }
            delete_row(env, &resolver, &uri);
            return Err(e);
        }
        Ok(Ok(uri_string(env, &uri)?))
    })
    .and_then(|r| r)
}

fn delete_row(env: &mut Env, resolver: &JObject, uri: &JObject) {
    let null = JObject::null();
    let deleted = env.call_method(
        resolver,
        jni_str!("delete"),
        jni_sig!("(Landroid/net/Uri;Ljava/lang/String;[Ljava/lang/String;)I"),
        &[uri.into(), (&null).into(), (&null).into()],
    );
    if deleted.is_err() && env.exception_check() {
        env.exception_clear();
    }
}

/// What to call, and with what, once a result has been read.
enum Delivery {
    Pick(PickDone, Result<Vec<PickedFile>, PlatformError>),
    Capture(CaptureDone, Result<PickedFile, PlatformError>),
}

/// Complete the pending picker / camera request if `KubunoActivity` holds a result for it. Called at start-up and
/// whenever the activity resumes (right after the system UI closes).
pub fn poll_results() {
    let delivery = with_activity(|env, activity| {
        let request = env.call_method(activity, jni_str!("resultRequest"), jni_sig!("()I"), &[])?.i()?;
        if request < 0 {
            return Ok(None);
        }
        let code = env.call_method(activity, jni_str!("resultCode"), jni_sig!("()I"), &[])?.i()?;
        let data = env.call_method(activity, jni_str!("resultData"), jni_sig!("()Landroid/content/Intent;"), &[])?.l()?;
        env.call_method(activity, jni_str!("clearResult"), jni_sig!("()V"), &[])?;
        let mut slot = pending();
        let delivery = match (slot.take(), request) {
            (Some(Pending::Pick(done)), REQ_PICK) => {
                let files = if code == RESULT_OK { picked_files(env, activity, &data) } else { Ok(Err(PlatformError::Cancelled)) };
                Delivery::Pick(done, files.unwrap_or_else(|e| Err(PlatformError::Failed(e.to_string()))))
            }
            (Some(Pending::Capture { uri, done }), REQ_CAPTURE) => {
                let file = capture_file(env, activity, uri.as_deref(), code == RESULT_OK);
                Delivery::Capture(done, file.unwrap_or_else(|e| Err(PlatformError::Failed(e.to_string()))))
            }
            (other, request) => {
                // A result nobody waits for (or of another kind): keep what is pending.
                log::warn!("KUBUNO: unexpected activity result {request}");
                *slot = other;
                return Ok(None);
            }
        };
        Ok(Some(delivery))
    });
    match delivery {
        Ok(Some(Delivery::Pick(done, result))) => done(result),
        Ok(Some(Delivery::Capture(done, result))) => done(result),
        Ok(None) => {}
        Err(e) => log::warn!("KUBUNO: cannot read the activity result: {e}"),
    }
}

/// The files of a `OPEN_DOCUMENT` result: its `ClipData` (several) or its data URI (one).
fn picked_files(env: &mut Env, activity: &JObject, data: &JObject) -> jni::errors::Result<Result<Vec<PickedFile>, PlatformError>> {
    if data.is_null() {
        return Ok(Err(PlatformError::Failed("the picker returned nothing".into())));
    }
    let mut uris: Vec<String> = Vec::new();
    let clip = env.call_method(data, jni_str!("getClipData"), jni_sig!("()Landroid/content/ClipData;"), &[])?.l()?;
    if clip.is_null() {
        let uri = env.call_method(data, jni_str!("getData"), jni_sig!("()Landroid/net/Uri;"), &[])?.l()?;
        if !uri.is_null() {
            uris.push(uri_string(env, &uri)?);
        }
    } else {
        let count = env.call_method(&clip, jni_str!("getItemCount"), jni_sig!("()I"), &[])?.i()?;
        for i in 0..count {
            let item = env.call_method(&clip, jni_str!("getItemAt"), jni_sig!("(I)Landroid/content/ClipData$Item;"), &[JValue::Int(i)])?.l()?;
            let uri = env.call_method(&item, jni_str!("getUri"), jni_sig!("()Landroid/net/Uri;"), &[])?.l()?;
            if !uri.is_null() {
                uris.push(uri_string(env, &uri)?);
            }
        }
    }
    if uris.is_empty() {
        return Ok(Err(PlatformError::Cancelled));
    }
    let mut files = Vec::with_capacity(uris.len());
    for uri in &uris {
        // One local frame per file: a long selection must not exhaust the references of the outer frame.
        let file = env.with_local_frame(32, |env| {
            let uri = parse_uri(env, uri)?;
            picked_file(env, activity, &uri)
        })?;
        match file {
            Ok(file) => files.push(file),
            Err(e) => return Ok(Err(e)),
        }
    }
    Ok(Ok(files))
}

/// The captured file of a camera result; an abandoned capture's MediaStore row is deleted.
fn capture_file(env: &mut Env, activity: &JObject, uri: Option<&str>, ok: bool) -> jni::errors::Result<Result<PickedFile, PlatformError>> {
    let Some(uri) = uri else { return Ok(Err(PlatformError::Failed("the camera was not started".into()))) };
    let uri = parse_uri(env, uri)?;
    if !ok {
        let resolver = resolver(env, activity)?;
        delete_row(env, &resolver, &uri);
        return Ok(Err(PlatformError::Cancelled));
    }
    picked_file(env, activity, &uri)
}

/// A `content://` URI as a [`PickedFile`]: name and size from the provider, the bytes through a file descriptor.
fn picked_file(env: &mut Env, activity: &JObject, uri: &JObject) -> jni::errors::Result<Result<PickedFile, PlatformError>> {
    let resolver = resolver(env, activity)?;
    let mut name = String::new();
    let mut listed_size: Option<u64> = None;
    // `query(uri, projection, selection, selectionArgs, sortOrder)` with `OpenableColumns.{DISPLAY_NAME, SIZE}`.
    let first = env.new_string("_display_name")?;
    let projection = env.new_object_array(2, jni_str!("java/lang/String"), &first)?;
    let size_column = env.new_string("_size")?;
    projection.set_element(env, 1, &size_column)?;
    let null = JObject::null();
    let cursor = env
        .call_method(
            &resolver,
            jni_str!("query"),
            jni_sig!("(Landroid/net/Uri;[Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;)Landroid/database/Cursor;"),
            &[uri.into(), (&projection).into(), (&null).into(), (&null).into(), (&null).into()],
        )?
        .l()?;
    if !cursor.is_null() {
        if env.call_method(&cursor, jni_str!("moveToFirst"), jni_sig!("()Z"), &[])?.z()? {
            let text = env.call_method(&cursor, jni_str!("getString"), jni_sig!("(I)Ljava/lang/String;"), &[JValue::Int(0)])?.l()?;
            if !text.is_null() {
                name = env.cast_local::<JString>(text)?.try_to_string(env)?;
            }
            if !env.call_method(&cursor, jni_str!("isNull"), jni_sig!("(I)Z"), &[JValue::Int(1)])?.z()? {
                let size = env.call_method(&cursor, jni_str!("getLong"), jni_sig!("(I)J"), &[JValue::Int(1)])?.j()?;
                listed_size = u64::try_from(size).ok();
            }
        }
        env.call_method(&cursor, jni_str!("close"), jni_sig!("()V"), &[])?;
    }
    if name.is_empty() {
        let segment = env.call_method(uri, jni_str!("getLastPathSegment"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
        if !segment.is_null() {
            name = env.cast_local::<JString>(segment)?.try_to_string(env)?;
        }
    }
    let ty = env.call_method(&resolver, jni_str!("getType"), jni_sig!("(Landroid/net/Uri;)Ljava/lang/String;"), &[uri.into()])?.l()?;
    let mut mime = if ty.is_null() { String::new() } else { env.cast_local::<JString>(ty)?.try_to_string(env)? };
    if mime.is_empty() {
        mime = mime_from_name(&name).unwrap_or_default().to_string();
    }
    let mode = env.new_string("r")?;
    let pfd = env
        .call_method(
            &resolver,
            jni_str!("openFileDescriptor"),
            jni_sig!("(Landroid/net/Uri;Ljava/lang/String;)Landroid/os/ParcelFileDescriptor;"),
            &[uri.into(), (&mode).into()],
        )?
        .l()?;
    if pfd.is_null() {
        return Ok(Err(PlatformError::Failed("the file cannot be opened".into())));
    }
    // `detachFd` hands the descriptor over: it is ours to close, which the `File` does when the PickedFile is dropped.
    let fd = env.call_method(&pfd, jni_str!("detachFd"), jni_sig!("()I"), &[])?.i()?;
    // SAFETY: `fd` is a valid, open descriptor that nothing else owns after `detachFd`.
    let file = unsafe { File::from_raw_fd(fd) };
    let on_disk = file.metadata().map(|m| m.len()).unwrap_or(0);
    let size = if on_disk > 0 { on_disk } else { listed_size.unwrap_or(0) };
    Ok(Ok(PickedFile::new(&name, &mime, size, Arc::new(FdSource(file)))))
}

/// A picked file read through its descriptor (`pread`: no shared cursor, so concurrent reads are safe).
struct FdSource(File);

impl FileSource for FdSource {
    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let mut out = vec![0u8; len];
        let mut filled = 0;
        while filled < len {
            let n = self.0.read_at(&mut out[filled..], offset + filled as u64)?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        out.truncate(filled);
        Ok(out)
    }
}
