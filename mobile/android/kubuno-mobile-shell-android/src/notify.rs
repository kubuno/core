//! Android local notifications: `NotificationManager` (with the app's notification channel) through JNI.
//!
//! Tapping a notification starts the app's launcher activity with the notification's id and payload as extras of its
//! intent; [`poll_launch_notification`] reads them (at start-up and whenever the activity resumes) and reports them as
//! a [`NotificationTap`]. `KubunoActivity` (the Java glue) forwards `onNewIntent` as `setIntent`, so a tap while the app
//! already runs reaches the handler too (the manifest sets `launchMode="singleTop"`; with the plain `NativeActivity`
//! only a tap that re-creates the activity does). Android 13+ also needs `android.permission.POST_NOTIFICATIONS` declared in the APK's manifest
//! (`[[package.metadata.android.uses_permission]]` of the module's Android crate).

use jni::objects::{JObject, JString, JValue};
use jni::{jni_sig, jni_str, Env};
use kubuno_mobile_platform::notify::{dispatch_tap, Notification, NotificationTap, Notifier, Permission};
use kubuno_mobile_platform::PlatformError;

use crate::jni_util::with_activity;

const CHANNEL_ID: &str = "kubuno_default";
const EXTRA_ID: &str = "kubuno.notification.id";
const EXTRA_PAYLOAD: &str = "kubuno.notification.payload";
const POST_NOTIFICATIONS: &str = "android.permission.POST_NOTIFICATIONS";
/// `PendingIntent.FLAG_UPDATE_CURRENT | FLAG_IMMUTABLE`.
const PENDING_FLAGS: i32 = 0x0800_0000 | 0x0400_0000;
/// `NotificationManager.IMPORTANCE_DEFAULT`.
const IMPORTANCE_DEFAULT: i32 = 3;

pub struct AndroidNotifier;

fn sdk_int(env: &mut Env) -> jni::errors::Result<i32> {
    env.get_static_field(jni_str!("android/os/Build$VERSION"), jni_str!("SDK_INT"), jni_sig!("I"))?.i()
}

fn manager<'l>(env: &mut Env<'l>, activity: &JObject) -> jni::errors::Result<JObject<'l>> {
    let service = env.new_string("notification")?;
    env.call_method(activity, jni_str!("getSystemService"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"), &[(&service).into()])?.l()
}

impl Notifier for AndroidNotifier {
    fn permission(&self) -> Result<Permission, PlatformError> {
        with_activity(|env, activity| {
            let nm = manager(env, activity)?;
            let enabled = env.call_method(&nm, jni_str!("areNotificationsEnabled"), jni_sig!("()Z"), &[])?.z()?;
            if enabled {
                return Ok(Permission::Granted);
            }
            // Android 13+ asks at runtime (we cannot tell "never asked" from "refused" without the result callback);
            // before it, disabled means refused in the system settings.
            Ok(if sdk_int(env)? >= 33 { Permission::NotDetermined } else { Permission::Denied })
        })
    }

    fn request_permission(&self) -> Result<(), PlatformError> {
        with_activity(|env, activity| {
            if sdk_int(env)? < 33 {
                return Ok(());
            }
            let name = env.new_string(POST_NOTIFICATIONS)?;
            let list = env.new_object_array(1, jni_str!("java/lang/String"), &name)?;
            env.call_method(activity, jni_str!("requestPermissions"), jni_sig!("([Ljava/lang/String;I)V"), &[(&list).into(), JValue::Int(4242)])?;
            Ok(())
        })
    }

    fn post(&self, n: &Notification) -> Result<(), PlatformError> {
        with_activity(|env, activity| {
            let nm = manager(env, activity)?;
            let channel_id = env.new_string(CHANNEL_ID)?;
            let builder = if sdk_int(env)? >= 26 {
                let name = env.new_string("Kubuno")?;
                let channel = env.new_object(
                    jni_str!("android/app/NotificationChannel"),
                    jni_sig!("(Ljava/lang/String;Ljava/lang/CharSequence;I)V"),
                    &[(&channel_id).into(), (&name).into(), JValue::Int(IMPORTANCE_DEFAULT)],
                )?;
                // Creating an existing channel is a no-op.
                env.call_method(&nm, jni_str!("createNotificationChannel"), jni_sig!("(Landroid/app/NotificationChannel;)V"), &[(&channel).into()])?;
                env.new_object(
                    jni_str!("android/app/Notification$Builder"),
                    jni_sig!("(Landroid/content/Context;Ljava/lang/String;)V"),
                    &[activity.into(), (&channel_id).into()],
                )?
            } else {
                env.new_object(jni_str!("android/app/Notification$Builder"), jni_sig!("(Landroid/content/Context;)V"), &[activity.into()])?
            };
            let icon = env.get_static_field(jni_str!("android/R$drawable"), jni_str!("ic_dialog_info"), jni_sig!("I"))?.i()?;
            env.call_method(&builder, jni_str!("setSmallIcon"), jni_sig!("(I)Landroid/app/Notification$Builder;"), &[JValue::Int(icon)])?;
            let title = env.new_string(&n.title)?;
            env.call_method(&builder, jni_str!("setContentTitle"), jni_sig!("(Ljava/lang/CharSequence;)Landroid/app/Notification$Builder;"), &[(&title).into()])?;
            let body = env.new_string(&n.body)?;
            env.call_method(&builder, jni_str!("setContentText"), jni_sig!("(Ljava/lang/CharSequence;)Landroid/app/Notification$Builder;"), &[(&body).into()])?;
            env.call_method(&builder, jni_str!("setAutoCancel"), jni_sig!("(Z)Landroid/app/Notification$Builder;"), &[JValue::Bool(true)])?;
            let pending = tap_intent(env, activity, n)?;
            env.call_method(&builder, jni_str!("setContentIntent"), jni_sig!("(Landroid/app/PendingIntent;)Landroid/app/Notification$Builder;"), &[(&pending).into()])?;
            let notification = env.call_method(&builder, jni_str!("build"), jni_sig!("()Landroid/app/Notification;"), &[])?.l()?;
            env.call_method(&nm, jni_str!("notify"), jni_sig!("(ILandroid/app/Notification;)V"), &[JValue::Int(n.id as i32), (&notification).into()])?;
            Ok(())
        })
    }

    fn cancel(&self, id: u32) -> Result<(), PlatformError> {
        with_activity(|env, activity| {
            let nm = manager(env, activity)?;
            env.call_method(&nm, jni_str!("cancel"), jni_sig!("(I)V"), &[JValue::Int(id as i32)])?;
            Ok(())
        })
    }
}

/// The `PendingIntent` that starts the app's launcher activity carrying the notification's id and payload.
fn tap_intent<'l>(env: &mut Env<'l>, activity: &JObject, n: &Notification) -> jni::errors::Result<JObject<'l>> {
    let pm = env.call_method(activity, jni_str!("getPackageManager"), jni_sig!("()Landroid/content/pm/PackageManager;"), &[])?.l()?;
    let package = env.call_method(activity, jni_str!("getPackageName"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
    let launch = env
        .call_method(&pm, jni_str!("getLaunchIntentForPackage"), jni_sig!("(Ljava/lang/String;)Landroid/content/Intent;"), &[(&package).into()])?
        .l()?;
    let key = env.new_string(EXTRA_ID)?;
    env.call_method(&launch, jni_str!("putExtra"), jni_sig!("(Ljava/lang/String;I)Landroid/content/Intent;"), &[(&key).into(), JValue::Int(n.id as i32)])?;
    let key = env.new_string(EXTRA_PAYLOAD)?;
    let payload = env.new_string(&n.payload)?;
    env.call_method(&launch, jni_str!("putExtra"), jni_sig!("(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;"), &[(&key).into(), (&payload).into()])?;
    env.call_static_method(
        jni_str!("android/app/PendingIntent"),
        jni_str!("getActivity"),
        jni_sig!("(Landroid/content/Context;ILandroid/content/Intent;I)Landroid/app/PendingIntent;"),
        &[activity.into(), JValue::Int(n.id as i32), (&launch).into(), JValue::Int(PENDING_FLAGS)],
    )?
    .l()
}

/// Report the notification that started (or resumed) the activity, if any: reads the extras of `getIntent()`, then
/// removes them so the tap is reported once.
pub fn poll_launch_notification() {
    let tap = with_activity(|env, activity| {
        let intent = env.call_method(activity, jni_str!("getIntent"), jni_sig!("()Landroid/content/Intent;"), &[])?.l()?;
        if intent.is_null() {
            return Ok(None);
        }
        let key = env.new_string(EXTRA_ID)?;
        let has = env.call_method(&intent, jni_str!("hasExtra"), jni_sig!("(Ljava/lang/String;)Z"), &[(&key).into()])?.z()?;
        if !has {
            return Ok(None);
        }
        let id = env.call_method(&intent, jni_str!("getIntExtra"), jni_sig!("(Ljava/lang/String;I)I"), &[(&key).into(), JValue::Int(-1)])?.i()?;
        let pkey = env.new_string(EXTRA_PAYLOAD)?;
        let payload = env.call_method(&intent, jni_str!("getStringExtra"), jni_sig!("(Ljava/lang/String;)Ljava/lang/String;"), &[(&pkey).into()])?.l()?;
        let payload = if payload.is_null() { String::new() } else { env.cast_local::<JString>(payload)?.try_to_string(env)? };
        env.call_method(&intent, jni_str!("removeExtra"), jni_sig!("(Ljava/lang/String;)V"), &[(&key).into()])?;
        env.call_method(&intent, jni_str!("removeExtra"), jni_sig!("(Ljava/lang/String;)V"), &[(&pkey).into()])?;
        Ok((id >= 0).then_some(NotificationTap { id: id as u32, payload }))
    });
    match tap {
        Ok(Some(tap)) => dispatch_tap(tap),
        Ok(None) => {}
        Err(e) => log::warn!("KUBUNO: cannot read the launch notification: {e}"),
    }
}
