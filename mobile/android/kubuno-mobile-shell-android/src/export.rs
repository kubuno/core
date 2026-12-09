//! The Android file export: save to the shared `Download` folder, "open with", share sheet, open a link - all through
//! JNI, no Java of our own.
//!
//! A file is saved with **MediaStore** (`MediaStore.Downloads`, Android 10+): the app needs no storage permission and
//! gets back a `content://` URI other apps can read, which is what the share sheet and "open with" hand over. On
//! Android 9 and older (API < 29) saving needs the legacy storage permission and is reported as unsupported. Sharing or
//! opening a file therefore leaves a copy in `Download`.

use jni::objects::{JObject, JValue};
use jni::{jni_sig, jni_str, Env};
use kubuno_mobile_platform::export::{FileExport, OutFile, SavedTo};
use kubuno_mobile_platform::PlatformError;

use crate::jni_util::with_activity;

pub struct AndroidExport;

/// `Intent.FLAG_GRANT_READ_URI_PERMISSION`.
const FLAG_GRANT_READ: i32 = 1;

impl FileExport for AndroidExport {
    fn save_file(&self, file: &OutFile) -> Result<SavedTo, PlatformError> {
        with_activity(|env, activity| match save_to_downloads_checked(env, activity, file)? {
            Some(uri) => Ok(Some(uri_string(env, &uri)?)),
            None => Ok(None),
        })
        .and_then(|saved| saved.map(SavedTo::Location).ok_or_else(sdk_error))
    }

    fn share_file(&self, file: &OutFile) -> Result<(), PlatformError> {
        with_activity(|env, activity| {
            let Some(uri) = save_to_downloads_checked(env, activity, file)? else { return Ok(Err(sdk_error())) };
            let intent = new_intent(env, "android.intent.action.SEND")?;
            set_type(env, &intent, &file.mime)?;
            let key = env.new_string("android.intent.extra.STREAM")?;
            env.call_method(
                &intent,
                jni_str!("putExtra"),
                jni_sig!("(Ljava/lang/String;Landroid/os/Parcelable;)Landroid/content/Intent;"),
                &[(&key).into(), (&uri).into()],
            )?;
            env.call_method(&intent, jni_str!("addFlags"), jni_sig!("(I)Landroid/content/Intent;"), &[JValue::Int(FLAG_GRANT_READ)])?;
            start_chooser(env, activity, &intent, "Share")?;
            Ok(Ok(()))
        })
        .and_then(|r| r)
    }

    fn open_file(&self, file: &OutFile) -> Result<(), PlatformError> {
        with_activity(|env, activity| {
            let Some(uri) = save_to_downloads_checked(env, activity, file)? else { return Ok(Err(sdk_error())) };
            let intent = new_intent(env, "android.intent.action.VIEW")?;
            let mime = env.new_string(&file.mime)?;
            env.call_method(
                &intent,
                jni_str!("setDataAndType"),
                jni_sig!("(Landroid/net/Uri;Ljava/lang/String;)Landroid/content/Intent;"),
                &[(&uri).into(), (&mime).into()],
            )?;
            env.call_method(&intent, jni_str!("addFlags"), jni_sig!("(I)Landroid/content/Intent;"), &[JValue::Int(FLAG_GRANT_READ)])?;
            start_chooser(env, activity, &intent, "Open with")?;
            Ok(Ok(()))
        })
        .and_then(|r| r)
    }

    fn share_text(&self, text: &str) -> Result<(), PlatformError> {
        with_activity(|env, activity| {
            let intent = new_intent(env, "android.intent.action.SEND")?;
            set_type(env, &intent, "text/plain")?;
            let key = env.new_string("android.intent.extra.TEXT")?;
            let value = env.new_string(text)?;
            env.call_method(
                &intent,
                jni_str!("putExtra"),
                jni_sig!("(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;"),
                &[(&key).into(), (&value).into()],
            )?;
            start_chooser(env, activity, &intent, "Share")
        })
    }

    fn open_url(&self, url: &str) -> Result<(), PlatformError> {
        with_activity(|env, activity| {
            let jurl = env.new_string(url)?;
            let uri = env
                .call_static_method(jni_str!("android/net/Uri"), jni_str!("parse"), jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"), &[(&jurl).into()])?
                .l()?;
            let action = env.new_string("android.intent.action.VIEW")?;
            let intent = env.new_object(jni_str!("android/content/Intent"), jni_sig!("(Ljava/lang/String;Landroid/net/Uri;)V"), &[(&action).into(), (&uri).into()])?;
            env.call_method(activity, jni_str!("startActivity"), jni_sig!("(Landroid/content/Intent;)V"), &[(&intent).into()])?;
            Ok(())
        })
    }
}

fn sdk_error() -> PlatformError {
    PlatformError::Unsupported("saving a file needs Android 10 or newer")
}

fn new_intent<'l>(env: &mut Env<'l>, action: &str) -> jni::errors::Result<JObject<'l>> {
    let action = env.new_string(action)?;
    env.new_object(jni_str!("android/content/Intent"), jni_sig!("(Ljava/lang/String;)V"), &[(&action).into()])
}

fn set_type(env: &mut Env, intent: &JObject, mime: &str) -> jni::errors::Result<()> {
    let mime = env.new_string(mime)?;
    env.call_method(intent, jni_str!("setType"), jni_sig!("(Ljava/lang/String;)Landroid/content/Intent;"), &[(&mime).into()])?;
    Ok(())
}

/// Wrap `intent` in a chooser (so a missing handler shows the system's message instead of crashing) and start it.
fn start_chooser(env: &mut Env, activity: &JObject, intent: &JObject, title: &str) -> jni::errors::Result<()> {
    let title = env.new_string(title)?;
    let chooser = env
        .call_static_method(
            jni_str!("android/content/Intent"),
            jni_str!("createChooser"),
            jni_sig!("(Landroid/content/Intent;Ljava/lang/CharSequence;)Landroid/content/Intent;"),
            &[intent.into(), (&title).into()],
        )?
        .l()?;
    env.call_method(activity, jni_str!("startActivity"), jni_sig!("(Landroid/content/Intent;)V"), &[(&chooser).into()])?;
    Ok(())
}

fn uri_string(env: &mut Env, uri: &JObject) -> jni::errors::Result<String> {
    let s = env.call_method(uri, jni_str!("toString"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
    let s = env.cast_local::<jni::objects::JString>(s)?;
    s.try_to_string(env)
}

/// The API level of the device.
fn sdk_int(env: &mut Env) -> jni::errors::Result<i32> {
    env.get_static_field(jni_str!("android/os/Build$VERSION"), jni_str!("SDK_INT"), jni_sig!("I"))?.i()
}

/// `save_to_downloads` when the device is Android 10+, else `None`.
fn save_to_downloads_checked<'l>(env: &mut Env<'l>, activity: &JObject, file: &OutFile) -> jni::errors::Result<Option<JObject<'l>>> {
    if sdk_int(env)? < 29 {
        return Ok(None);
    }
    save_to_downloads(env, activity, file).map(Some)
}

/// Insert the file into `MediaStore.Downloads` (marked pending while it is written) and return its `content://` URI.
fn save_to_downloads<'l>(env: &mut Env<'l>, activity: &JObject, file: &OutFile) -> jni::errors::Result<JObject<'l>> {
    let resolver = env.call_method(activity, jni_str!("getContentResolver"), jni_sig!("()Landroid/content/ContentResolver;"), &[])?.l()?;
    let values = env.new_object(jni_str!("android/content/ContentValues"), jni_sig!("()V"), &[])?;
    put_string(env, &values, "_display_name", &file.name)?;
    put_string(env, &values, "mime_type", &file.mime)?;
    put_string(env, &values, "relative_path", "Download/")?;
    put_int(env, &values, "is_pending", 1)?;
    let collection = env
        .get_static_field(jni_str!("android/provider/MediaStore$Downloads"), jni_str!("EXTERNAL_CONTENT_URI"), jni_sig!("Landroid/net/Uri;"))?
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
        return Err(jni::errors::Error::JavaException);
    }
    let stream = env
        .call_method(&resolver, jni_str!("openOutputStream"), jni_sig!("(Landroid/net/Uri;)Ljava/io/OutputStream;"), &[(&uri).into()])?
        .l()?;
    if stream.is_null() {
        return Err(jni::errors::Error::JavaException);
    }
    let array = env.byte_array_from_slice(&file.bytes)?;
    env.call_method(&stream, jni_str!("write"), jni_sig!("([B)V"), &[(&array).into()])?;
    env.call_method(&stream, jni_str!("close"), jni_sig!("()V"), &[])?;
    // Written: let other apps see it.
    put_int(env, &values, "is_pending", 0)?;
    env.call_method(
        &resolver,
        jni_str!("update"),
        jni_sig!("(Landroid/net/Uri;Landroid/content/ContentValues;Ljava/lang/String;[Ljava/lang/String;)I"),
        &[(&uri).into(), (&values).into(), (&JObject::null()).into(), (&JObject::null()).into()],
    )?;
    Ok(uri)
}

fn put_string(env: &mut Env, values: &JObject, key: &str, value: &str) -> jni::errors::Result<()> {
    let key = env.new_string(key)?;
    let value = env.new_string(value)?;
    env.call_method(values, jni_str!("put"), jni_sig!("(Ljava/lang/String;Ljava/lang/String;)V"), &[(&key).into(), (&value).into()])?;
    Ok(())
}

fn put_int(env: &mut Env, values: &JObject, key: &str, value: i32) -> jni::errors::Result<()> {
    let key = env.new_string(key)?;
    let boxed = env.new_object(jni_str!("java/lang/Integer"), jni_sig!("(I)V"), &[JValue::Int(value)])?;
    env.call_method(values, jni_str!("put"), jni_sig!("(Ljava/lang/String;Ljava/lang/Integer;)V"), &[(&key).into(), (&boxed).into()])?;
    Ok(())
}
