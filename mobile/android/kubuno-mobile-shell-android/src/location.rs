//! Android geolocation: `LocationManager` through JNI, with two small pieces of Java glue (`java/`).
//!
//! * `KubunoLocation` (a `LocationListener`) forwards every fix to the two static natives registered here with
//!   `RegisterNatives` the first time a request starts (no exported JNI symbol: it works whatever the way the Rust code
//!   is linked into the module's library). Callbacks arrive on the Java main thread.
//! * `KubunoActivity` keeps `onRequestPermissionsResult`; a short-lived thread reads it while a request is pending (the
//!   system can answer without pausing the activity, for instance when the user chose "don't ask again").
//!
//! The module's manifest declares `ACCESS_FINE_LOCATION` and `ACCESS_COARSE_LOCATION` (`[[package.metadata.android.uses_permission]]`
//! of its Android crate); the runtime prompt asks for both so the user may grant "approximate" only, in which case just
//! the network provider runs. A one-shot request listens until a fix accurate enough arrives (or the timeout, when the
//! best fix so far is returned); a watch forwards every fix.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jni::objects::{Global, JClass, JObject, JValue};
use jni::strings::JNIStr;
use jni::sys::{jdouble, jlong};
use jni::{jni_sig, jni_str, native_method, Env};
use kubuno_mobile_platform::location::{Accuracy, LocationOptions, Locator, PermissionDone, Permission, Position, PositionDone, WatchCallback, WatchHandle};
use kubuno_mobile_platform::PlatformError;

use crate::jni_util::with_activity;

const FINE: &str = "android.permission.ACCESS_FINE_LOCATION";
const COARSE: &str = "android.permission.ACCESS_COARSE_LOCATION";
const GLUE_LISTENER: &str = "com.kubuno.mobile.KubunoLocation";
const REQ_LOCATION: i32 = 0x4B03;
/// `PackageManager.PERMISSION_GRANTED`.
const PERMISSION_GRANTED: i32 = 0;
/// How long a pending permission request is waited for (the user may leave the dialog open).
const PERMISSION_WAIT: Duration = Duration::from_secs(600);

/// What a listener reports.
enum Event {
    Fix(Position),
    /// A provider was switched on (`true`) or off (`false`).
    Provider(bool),
}

type Sink = Arc<dyn Fn(Event) + Send + Sync>;

static SINKS: Mutex<Option<HashMap<i64, Sink>>> = Mutex::new(None);
static NEXT_ID: AtomicI64 = AtomicI64::new(1);
static NATIVES_READY: AtomicBool = AtomicBool::new(false);
/// Set once the user answered a request with a refusal: "not asked yet" cannot be told from "refused" otherwise.
static REFUSED: AtomicBool = AtomicBool::new(false);
static WAITERS: Mutex<Vec<PermissionDone>> = Mutex::new(Vec::new());

fn sinks() -> std::sync::MutexGuard<'static, Option<HashMap<i64, Sink>>> {
    SINKS.lock().unwrap_or_else(|e| e.into_inner())
}

fn dispatch(id: i64, event: Event) {
    let sink = sinks().as_ref().and_then(|m| m.get(&id).cloned());
    if let Some(sink) = sink {
        sink(event);
    }
}

const NATIVE_FIX: jni::NativeMethod = native_method! {
    java_type = "com.kubuno.mobile.KubunoLocation",
    static fn native_fix(id: jlong, lat: jdouble, lon: jdouble, accuracy: jdouble, altitude: jdouble, bearing: jdouble, speed: jdouble, time_ms: jlong) -> void,
};

const NATIVE_PROVIDER: jni::NativeMethod = native_method! {
    java_type = "com.kubuno.mobile.KubunoLocation",
    static fn native_provider(id: jlong, enabled: jboolean) -> void,
};

#[allow(clippy::too_many_arguments)]
fn native_fix<'l>(
    _env: &mut Env<'l>,
    _class: JClass<'l>,
    id: jlong,
    lat: jdouble,
    lon: jdouble,
    accuracy: jdouble,
    altitude: jdouble,
    bearing: jdouble,
    speed: jdouble,
    time_ms: jlong,
) -> jni::errors::Result<()> {
    if let Some(position) = Position::from_raw(lat, lon, accuracy, altitude, bearing, speed, time_ms) {
        dispatch(id, Event::Fix(position));
    }
    Ok(())
}

fn native_provider<'l>(_env: &mut Env<'l>, _class: JClass<'l>, id: jlong, enabled: bool) -> jni::errors::Result<()> {
    dispatch(id, Event::Provider(enabled));
    Ok(())
}

/// Register the two natives of `KubunoLocation` (once). The class is loaded through the activity's class loader: a
/// native thread's `FindClass` cannot see the app's classes.
fn ensure_natives(env: &mut Env, activity: &JObject) -> jni::errors::Result<()> {
    if NATIVES_READY.load(Ordering::Acquire) {
        return Ok(());
    }
    let loader = env.call_method(activity, jni_str!("getClassLoader"), jni_sig!("()Ljava/lang/ClassLoader;"), &[])?.l()?;
    let name = env.new_string(GLUE_LISTENER)?;
    let class = env.call_method(&loader, jni_str!("loadClass"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"), &[(&name).into()])?.l()?;
    let class = env.cast_local::<JClass>(class)?;
    // SAFETY: both functions match the Java declarations (static natives with the signatures of the macro).
    unsafe { env.register_native_methods(&class, &[NATIVE_FIX, NATIVE_PROVIDER])? };
    NATIVES_READY.store(true, Ordering::Release);
    Ok(())
}

fn granted(env: &mut Env, activity: &JObject, permission: &str) -> jni::errors::Result<bool> {
    let name = env.new_string(permission)?;
    let r = env.call_method(activity, jni_str!("checkSelfPermission"), jni_sig!("(Ljava/lang/String;)I"), &[(&name).into()])?.i()?;
    Ok(r == PERMISSION_GRANTED)
}

fn permission_state() -> Result<Permission, PlatformError> {
    with_activity(|env, activity| {
        if granted(env, activity, FINE)? || granted(env, activity, COARSE)? {
            return Ok(Permission::Granted);
        }
        Ok(if REFUSED.load(Ordering::Relaxed) { Permission::Denied } else { Permission::NotDetermined })
    })
}

fn require_permission() -> Result<(), PlatformError> {
    match permission_state()? {
        Permission::Granted => Ok(()),
        _ => Err(PlatformError::PermissionDenied("location")),
    }
}

fn location_manager<'l>(env: &mut Env<'l>, activity: &JObject) -> jni::errors::Result<JObject<'l>> {
    let service = env.new_string("location")?;
    env.call_method(activity, jni_str!("getSystemService"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"), &[(&service).into()])?.l()
}

fn clear_exception(env: &mut Env) {
    if env.exception_check() {
        env.exception_clear();
    }
}

/// The providers to listen to for `accuracy`, given what the user granted.
fn providers_for(accuracy: Accuracy, fine: bool) -> Vec<&'static str> {
    match accuracy {
        Accuracy::Coarse => vec!["network"],
        _ if fine => vec!["gps", "network"],
        _ => vec!["network"],
    }
}

/// A started listener: stopping it unregisters from the `LocationManager` and forgets the sink.
struct Started {
    id: i64,
    listener: Global<JObject<'static>>,
    providers: Vec<&'static str>,
}

fn start_updates(options: &LocationOptions, sink: Sink) -> Result<Started, PlatformError> {
    require_permission()?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    sinks().get_or_insert_with(HashMap::new).insert(id, sink);
    let started = with_activity(|env, activity| {
        ensure_natives(env, activity)?;
        let fine = granted(env, activity, FINE)?;
        let lm = location_manager(env, activity)?;
        let listener = env.new_object(jni_str!("com/kubuno/mobile/KubunoLocation"), jni_sig!("(J)V"), &[JValue::Long(id)])?;
        let looper = env.call_static_method(jni_str!("android/os/Looper"), jni_str!("getMainLooper"), jni_sig!("()Landroid/os/Looper;"), &[])?.l()?;
        let mut registered = Vec::new();
        for provider in providers_for(options.accuracy, fine) {
            let name = env.new_string(provider)?;
            let enabled = env.call_method(&lm, jni_str!("isProviderEnabled"), jni_sig!("(Ljava/lang/String;)Z"), &[(&name).into()])?.z().unwrap_or(false);
            if !enabled {
                clear_exception(env);
                continue;
            }
            let request = env.call_method(
                &lm,
                jni_str!("requestLocationUpdates"),
                jni_sig!("(Ljava/lang/String;JFLandroid/location/LocationListener;Landroid/os/Looper;)V"),
                &[(&name).into(), JValue::Long(options.min_interval.as_millis() as i64), JValue::Float(options.min_distance_m), (&listener).into(), (&looper).into()],
            );
            match request {
                Ok(_) => registered.push(provider),
                // A provider the granted permission does not cover (SecurityException): try the others.
                Err(_) => clear_exception(env),
            }
        }
        if registered.is_empty() {
            return Ok(None);
        }
        let listener = env.new_global_ref(&listener)?;
        Ok(Some(Started { id, listener, providers: registered }))
    });
    match started {
        Ok(Some(s)) => Ok(s),
        Ok(None) => {
            sinks().as_mut().map(|m| m.remove(&id));
            Err(PlatformError::Unavailable("location services are turned off"))
        }
        Err(e) => {
            sinks().as_mut().map(|m| m.remove(&id));
            Err(e)
        }
    }
}

fn stop_updates(started: Started) {
    sinks().as_mut().map(|m| m.remove(&started.id));
    let result = with_activity(|env, activity| {
        let lm = location_manager(env, activity)?;
        let listener = env.new_local_ref(&started.listener)?;
        env.call_method(&lm, jni_str!("removeUpdates"), jni_sig!("(Landroid/location/LocationListener;)V"), &[(&listener).into()])?;
        Ok(())
    });
    if let Err(e) = result {
        log::warn!("KUBUNO: cannot stop the location updates: {e}");
    }
}

/// Whether any provider of `providers` is still on (checked off the Java callback thread).
fn any_provider_on(providers: &[&'static str]) -> bool {
    with_activity(|env, activity| {
        let lm = location_manager(env, activity)?;
        for provider in providers {
            let name = env.new_string(provider)?;
            if env.call_method(&lm, jni_str!("isProviderEnabled"), jni_sig!("(Ljava/lang/String;)Z"), &[(&name).into()])?.z()? {
                return Ok(true);
            }
        }
        Ok(false)
    })
    .unwrap_or(true)
}

/// A `Location` float property guarded by its `hasX()` flag; NaN when absent.
fn optional_float(env: &mut Env, location: &JObject, has: &JNIStr, get: &JNIStr) -> jni::errors::Result<f64> {
    if !env.call_method(location, has, jni_sig!("()Z"), &[])?.z()? {
        return Ok(f64::NAN);
    }
    Ok(f64::from(env.call_method(location, get, jni_sig!("()F"), &[])?.f()?))
}

/// The newest last-known fix not older than `max_age`, if any.
fn cached_position(options: &LocationOptions) -> Result<Option<Position>, PlatformError> {
    if options.max_age.is_zero() {
        return Ok(None);
    }
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let limit = now_ms - options.max_age.as_millis() as i64;
    with_activity(|env, activity| {
        let fine = granted(env, activity, FINE)?;
        let lm = location_manager(env, activity)?;
        let mut best: Option<Position> = None;
        for provider in providers_for(options.accuracy, fine) {
            env.with_local_frame(8, |env| {
                let name = env.new_string(provider)?;
                let location = match env.call_method(&lm, jni_str!("getLastKnownLocation"), jni_sig!("(Ljava/lang/String;)Landroid/location/Location;"), &[(&name).into()]) {
                    Ok(v) => v.l()?,
                    Err(_) => {
                        clear_exception(env);
                        return Ok::<(), jni::errors::Error>(());
                    }
                };
                if location.is_null() {
                    return Ok(());
                }
                let time = env.call_method(&location, jni_str!("getTime"), jni_sig!("()J"), &[])?.j()?;
                if time < limit {
                    return Ok(());
                }
                let accuracy = optional_float(env, &location, jni_str!("hasAccuracy"), jni_str!("getAccuracy"))?;
                let bearing = optional_float(env, &location, jni_str!("hasBearing"), jni_str!("getBearing"))?;
                let speed = optional_float(env, &location, jni_str!("hasSpeed"), jni_str!("getSpeed"))?;
                let altitude = if env.call_method(&location, jni_str!("hasAltitude"), jni_sig!("()Z"), &[])?.z()? {
                    env.call_method(&location, jni_str!("getAltitude"), jni_sig!("()D"), &[])?.d()?
                } else {
                    f64::NAN
                };
                let lat = env.call_method(&location, jni_str!("getLatitude"), jni_sig!("()D"), &[])?.d()?;
                let lon = env.call_method(&location, jni_str!("getLongitude"), jni_sig!("()D"), &[])?.d()?;
                if let Some(p) = Position::from_raw(lat, lon, accuracy, altitude, bearing, speed, time) {
                    if best.is_none_or(|b| p.timestamp > b.timestamp) {
                        best = Some(p);
                    }
                }
                Ok(())
            })?;
        }
        Ok(best)
    })
}

pub struct AndroidLocator;

impl Locator for AndroidLocator {
    fn permission(&self) -> Result<Permission, PlatformError> {
        permission_state()
    }

    fn request_permission(&self, done: PermissionDone) {
        match permission_state() {
            Ok(Permission::Granted) => return done(Ok(Permission::Granted)),
            Ok(_) => {}
            Err(e) => return done(Err(e)),
        }
        let first = {
            let mut waiters = WAITERS.lock().unwrap_or_else(|e| e.into_inner());
            waiters.push(done);
            waiters.len() == 1
        };
        if !first {
            return;
        }
        let asked = with_activity(|env, activity| {
            let fine = env.new_string(FINE)?;
            let list = env.new_object_array(2, jni_str!("java/lang/String"), &fine)?;
            let coarse = env.new_string(COARSE)?;
            list.set_element(env, 1, &coarse)?;
            env.call_method(activity, jni_str!("requestPermissions"), jni_sig!("([Ljava/lang/String;I)V"), &[(&list).into(), JValue::Int(REQ_LOCATION)])?;
            Ok(())
        });
        match asked {
            Ok(()) => {
                std::thread::spawn(wait_for_permission_answer);
            }
            Err(e) => finish_waiters(Err(e)),
        }
    }

    fn current(&self, options: LocationOptions, done: PositionDone) {
        if let Err(e) = require_permission() {
            return done(Err(e));
        }
        match cached_position(&options) {
            Ok(Some(p)) => return done(Ok(p)),
            Ok(None) => {}
            Err(e) => return done(Err(e)),
        }
        let (tx, rx) = mpsc::channel::<Position>();
        let tx = Mutex::new(tx);
        let sink: Sink = Arc::new(move |event| {
            if let Event::Fix(p) = event {
                let _ = tx.lock().unwrap_or_else(|e| e.into_inner()).send(p);
            }
        });
        let started = match start_updates(&options, sink) {
            Ok(s) => s,
            Err(e) => return done(Err(e)),
        };
        let good_enough = options.accuracy.good_enough_m();
        std::thread::spawn(move || {
            let deadline = Instant::now() + options.timeout;
            let mut best: Option<Position> = None;
            let result = loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left) {
                    Ok(p) => {
                        if best.is_none_or(|b| p.accuracy_m <= b.accuracy_m) {
                            best = Some(p);
                        }
                        if p.accuracy_m <= good_enough {
                            break Ok(p);
                        }
                    }
                    // The deadline: the best fix so far beats no answer.
                    Err(_) => break best.ok_or(PlatformError::Timeout),
                }
            };
            stop_updates(started);
            done(result);
        });
    }

    fn watch(&self, options: LocationOptions, callback: WatchCallback) -> WatchHandle {
        let callback = Arc::new(Mutex::new(callback));
        let started_providers: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let sink: Sink = {
            let callback = callback.clone();
            let providers = started_providers.clone();
            Arc::new(move |event| match event {
                Event::Fix(p) => (callback.lock().unwrap_or_else(|e| e.into_inner()))(Ok(p)),
                Event::Provider(false) => {
                    // Reported only when nothing is left to deliver fixes; checked off the Java thread.
                    let callback = callback.clone();
                    let providers = providers.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    std::thread::spawn(move || {
                        if !any_provider_on(&providers) {
                            (callback.lock().unwrap_or_else(|e| e.into_inner()))(Err(PlatformError::Unavailable("location services were turned off")));
                        }
                    });
                }
                Event::Provider(true) => {}
            })
        };
        match start_updates(&options, sink) {
            Ok(started) => {
                *started_providers.lock().unwrap_or_else(|e| e.into_inner()) = started.providers.clone();
                WatchHandle::new(move || stop_updates(started))
            }
            Err(e) => {
                (callback.lock().unwrap_or_else(|e| e.into_inner()))(Err(e));
                WatchHandle::inert()
            }
        }
    }
}

/// Complete every pending permission request with `result`.
fn finish_waiters(result: Result<Permission, PlatformError>) {
    let waiters = std::mem::take(&mut *WAITERS.lock().unwrap_or_else(|e| e.into_inner()));
    for done in waiters {
        done(result.clone());
    }
}

/// Read the answer `KubunoActivity` keeps for our request code, until it arrives.
fn wait_for_permission_answer() {
    let deadline = Instant::now() + PERMISSION_WAIT;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
        let answer = with_activity(|env, activity| {
            let request = env.call_method(activity, jni_str!("permissionRequest"), jni_sig!("()I"), &[])?.i()?;
            if request != REQ_LOCATION {
                return Ok(false);
            }
            env.call_method(activity, jni_str!("clearPermission"), jni_sig!("()V"), &[])?;
            Ok(true)
        });
        match answer {
            Ok(true) => {
                let state = permission_state();
                if state != Ok(Permission::Granted) {
                    REFUSED.store(true, Ordering::Relaxed);
                }
                finish_waiters(state);
                return;
            }
            Ok(false) => {}
            Err(e) => return finish_waiters(Err(e)),
        }
    }
    finish_waiters(Err(PlatformError::Timeout));
}

