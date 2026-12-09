//! The Android clipboard: `ClipboardManager` through JNI.

use jni::objects::JString;
use jni::{jni_sig, jni_str};
use kubuno_mobile_platform::clipboard::Clipboard;
use kubuno_mobile_platform::PlatformError;

use crate::jni_util::with_activity;

pub struct AndroidClipboard;

impl Clipboard for AndroidClipboard {
    fn set_text(&self, text: &str) -> Result<(), PlatformError> {
        with_activity(|env, activity| {
            let service = env.new_string("clipboard")?;
            let manager = env
                .call_method(
                    activity,
                    jni_str!("getSystemService"),
                    jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                    &[(&service).into()],
                )?
                .l()?;
            let label = env.new_string("Kubuno")?;
            let value = env.new_string(text)?;
            let clip = env
                .call_static_method(
                    jni_str!("android/content/ClipData"),
                    jni_str!("newPlainText"),
                    jni_sig!("(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Landroid/content/ClipData;"),
                    &[(&label).into(), (&value).into()],
                )?
                .l()?;
            env.call_method(&manager, jni_str!("setPrimaryClip"), jni_sig!("(Landroid/content/ClipData;)V"), &[(&clip).into()])?;
            Ok(())
        })
    }

    fn text(&self) -> Result<Option<String>, PlatformError> {
        with_activity(|env, activity| {
            let service = env.new_string("clipboard")?;
            let manager = env
                .call_method(
                    activity,
                    jni_str!("getSystemService"),
                    jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                    &[(&service).into()],
                )?
                .l()?;
            let clip = env.call_method(&manager, jni_str!("getPrimaryClip"), jni_sig!("()Landroid/content/ClipData;"), &[])?.l()?;
            if clip.is_null() {
                return Ok(None);
            }
            let count = env.call_method(&clip, jni_str!("getItemCount"), jni_sig!("()I"), &[])?.i()?;
            if count < 1 {
                return Ok(None);
            }
            let item = env
                .call_method(&clip, jni_str!("getItemAt"), jni_sig!("(I)Landroid/content/ClipData$Item;"), &[jni::JValue::Int(0)])?
                .l()?;
            let chars = env
                .call_method(&item, jni_str!("coerceToText"), jni_sig!("(Landroid/content/Context;)Ljava/lang/CharSequence;"), &[activity.into()])?
                .l()?;
            if chars.is_null() {
                return Ok(None);
            }
            let text = env.call_method(&chars, jni_str!("toString"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
            let text = env.cast_local::<JString>(text)?;
            Ok(Some(text.try_to_string(env)?))
        })
    }
}
