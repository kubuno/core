//! JNI plumbing shared by the platform services: run a closure with a JNI environment for the current thread and the
//! activity (a `Context`), mapping every failure to a [`PlatformError`].

use jni::objects::JObject;
use jni::{Env, JavaVM};
use kubuno_mobile_platform::PlatformError;

/// Run `f` with the JNI environment of the current thread (attached if needed) and the activity, inside a local frame.
/// A Java exception raised by `f` is described in the log, cleared, and returned as [`PlatformError::Failed`].
pub fn with_activity<T>(f: impl FnOnce(&mut Env, &JObject) -> jni::errors::Result<T>) -> Result<T, PlatformError> {
    let vm = JavaVM::singleton().map_err(|e| PlatformError::Failed(format!("JVM: {e}")))?;
    let context_ptr = ndk_context::android_context().context();
    if context_ptr.is_null() {
        return Err(PlatformError::Failed("no activity".into()));
    }
    vm.attach_current_thread(|env| {
        env.with_local_frame(48, |env| {
            // SAFETY: ndk-context hands out the live activity jobject for this process; it is valid for the call.
            let activity = unsafe { JObject::from_raw(env, context_ptr.cast()) };
            let result = f(env, &activity);
            if result.is_err() && env.exception_check() {
                env.exception_describe();
                env.exception_clear();
            }
            result
        })
    })
    .map_err(|e: jni::errors::Error| PlatformError::Failed(e.to_string()))
}
