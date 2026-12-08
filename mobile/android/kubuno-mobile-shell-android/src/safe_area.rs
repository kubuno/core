//! The Android window insets the content is laid out inside: the status bar at the top (its clock / icons) and the
//! navigation / gesture bar at the bottom.
//!
//! The shell draws edge to edge (the screen background fills the whole surface), so without this the status bar would
//! overlap an app's header. iOS reads `safeAreaInsets` from UIKit; Android has no equivalent on the NDK
//! `NativeWindow`, so we read the platform's `status_bar_height` and `navigation_bar_height` dimension resources
//! through JNI (present on every API level, in physical pixels) and hand them to the renderer with
//! [`kubuno_mobile_render::ViewRenderer::set_safe_area`]. Pure JNI from the NativeActivity, like the secret store - no
//! Java/Kotlin of our own.

use jni::objects::{JObject, JValue};
use jni::{jni_sig, jni_str, Env, JavaVM};

/// The top (status bar) and bottom (navigation / gesture bar) insets in physical pixels, read from the platform
/// dimension resources. `None` if the JNI calls fail (the renderer then falls back to its phone default).
pub fn system_insets_px() -> Option<(f32, f32)> {
    let vm = JavaVM::singleton().ok()?;
    // The activity (a `Context`) android-activity published through ndk-context at start-up.
    let context_ptr = ndk_context::android_context().context();
    if context_ptr.is_null() {
        return None;
    }
    let (top, bottom) = vm
        .attach_current_thread(|env| {
            env.with_local_frame(16, |env| {
                // SAFETY: ndk-context hands out the live activity jobject for this process; it is valid for the call.
                let context = unsafe { JObject::from_raw(env, context_ptr.cast()) };
                let top = dimen_px(env, &context, "status_bar_height").unwrap_or(0);
                let bottom = dimen_px(env, &context, "navigation_bar_height").unwrap_or(0);
                Ok::<(i32, i32), jni::errors::Error>((top, bottom))
            })
        })
        .ok()?;
    Some((top.max(0) as f32, bottom.max(0) as f32))
}

/// The pixel value of an `android` framework dimension resource (e.g. `status_bar_height`), or 0 when absent.
fn dimen_px(env: &mut Env, context: &JObject, name: &str) -> jni::errors::Result<i32> {
    let resources = env
        .call_method(context, jni_str!("getResources"), jni_sig!("()Landroid/content/res/Resources;"), &[])?
        .l()?;
    let jname = env.new_string(name)?;
    let dimen = env.new_string("dimen")?;
    let android = env.new_string("android")?;
    let id = env
        .call_method(
            &resources,
            jni_str!("getIdentifier"),
            jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I"),
            &[(&jname).into(), (&dimen).into(), (&android).into()],
        )?
        .i()?;
    if id == 0 {
        return Ok(0);
    }
    env.call_method(&resources, jni_str!("getDimensionPixelSize"), jni_sig!("(I)I"), &[JValue::Int(id)])?.i()
}
