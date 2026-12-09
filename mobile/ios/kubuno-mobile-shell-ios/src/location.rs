//! iOS geolocation: `CLLocationManager` through objc2.
//!
//! Every manager and its session state live on the main thread (CoreLocation delivers its delegate callbacks on the run
//! loop of the thread that created the manager): a call from another thread hops to the main queue first. One manager
//! per request (a one-shot uses `requestLocation`, a watch `startUpdatingLocation`), all sharing one delegate object
//! that finds the request from the manager the callback names. Permission is "when in use": the app's `Info.plist` must
//! carry `NSLocationWhenInUseUsageDescription`, otherwise the system never shows the prompt.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use kubuno_mobile_platform::location::{Accuracy, LocationOptions, Locator, Permission, PermissionDone, Position, PositionDone, WatchCallback, WatchHandle};
use kubuno_mobile_platform::PlatformError;
use objc2::rc::Id;
use objc2::runtime::AnyObject;
use objc2::{class, declare_class, msg_send, msg_send_id, mutability, ClassType, DeclaredClass, Encode, Encoding};
use objc2_foundation::NSObject;

#[link(name = "CoreLocation", kind = "framework")]
extern "C" {}

extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(queue: *const c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

/// `CLLocationCoordinate2D`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Coordinate {
    latitude: f64,
    longitude: f64,
}

// SAFETY: the layout and the encoding are those of CoreLocation's `CLLocationCoordinate2D` (two doubles).
unsafe impl Encode for Coordinate {
    const ENCODING: Encoding = Encoding::Struct("CLLocationCoordinate2D", &[Encoding::Double, Encoding::Double]);
}

/// `CLLocationAccuracy` values and `kCLDistanceFilterNone`.
const ACCURACY_NAVIGATION: f64 = -2.0;
const ACCURACY_HUNDRED_METERS: f64 = 100.0;
const ACCURACY_KILOMETER: f64 = 1000.0;
const DISTANCE_FILTER_NONE: f64 = -1.0;
/// `kCLErrorLocationUnknown` (a transient failure: CoreLocation keeps trying) and `kCLErrorDenied`.
const ERROR_LOCATION_UNKNOWN: isize = 0;
const ERROR_DENIED: isize = 1;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

enum Kind {
    OneShot(Option<PositionDone>),
    Watch(WatchCallback),
}

struct Session {
    manager: Id<AnyObject>,
    kind: Kind,
}

thread_local! {
    /// The live requests, by id (main thread only).
    static SESSIONS: RefCell<HashMap<u64, Session>> = RefCell::new(HashMap::new());
    /// The one delegate every manager shares (a manager keeps its delegate weakly).
    static DELEGATE: RefCell<Option<Id<LocationDelegate>>> = const { RefCell::new(None) };
    /// The manager that showed the permission prompt, and who waits for the answer.
    static PROMPT: RefCell<Option<Id<AnyObject>>> = const { RefCell::new(None) };
    static WAITERS: RefCell<Vec<PermissionDone>> = const { RefCell::new(Vec::new()) };
}

declare_class!(
    struct LocationDelegate;

    // SAFETY: NSObject has no subclassing requirements, the class has no ivars and implements no Drop.
    unsafe impl ClassType for LocationDelegate {
        type Super = NSObject;
        type Mutability = mutability::InteriorMutable;
        const NAME: &'static str = "KubunoLocationDelegate";
    }

    impl DeclaredClass for LocationDelegate {}

    // The `CLLocationManagerDelegate` methods CoreLocation calls (it dispatches on the selectors).
    unsafe impl LocationDelegate {
        #[method(locationManager:didUpdateLocations:)]
        fn did_update(&self, manager: &AnyObject, locations: &AnyObject) {
            on_locations(manager, locations);
        }

        #[method(locationManager:didFailWithError:)]
        fn did_fail(&self, manager: &AnyObject, error: &AnyObject) {
            // SAFETY: `-[NSError code]` is a plain property read.
            let code: isize = unsafe { msg_send![error, code] };
            on_error(manager, code);
        }

        // iOS 14 and newer.
        #[method(locationManagerDidChangeAuthorization:)]
        fn did_change_authorization(&self, _manager: &AnyObject) {
            on_permission_changed();
        }

        // Before iOS 14.
        #[method(locationManager:didChangeAuthorizationStatus:)]
        fn did_change_status(&self, _manager: &AnyObject, _status: i32) {
            on_permission_changed();
        }
    }
);

fn on_main_thread() -> bool {
    // SAFETY: `+[NSThread isMainThread]` takes no argument and returns a BOOL.
    unsafe { msg_send![class!(NSThread), isMainThread] }
}

/// Run `f` on the main thread: at once when already there, else on the main dispatch queue.
fn run_on_main(f: impl FnOnce() + Send + 'static) {
    if on_main_thread() {
        return f();
    }
    extern "C" fn trampoline(context: *mut c_void) {
        // SAFETY: `context` is the `Box<Box<dyn FnOnce()>>` leaked below, handed back exactly once.
        let f = unsafe { Box::from_raw(context.cast::<Box<dyn FnOnce() + Send>>()) };
        f();
    }
    let boxed: Box<Box<dyn FnOnce() + Send>> = Box::new(Box::new(f));
    // SAFETY: the main queue outlives the process; `trampoline` frees the context it receives.
    unsafe { dispatch_async_f(&raw const _dispatch_main_q, Box::into_raw(boxed).cast(), trampoline) };
}

fn delegate() -> Id<LocationDelegate> {
    DELEGATE.with(|d| {
        d.borrow_mut()
            .get_or_insert_with(|| {
                // SAFETY: a plain `alloc` / `init` of the class declared above.
                unsafe { msg_send_id![LocationDelegate::alloc(), init] }
            })
            .clone()
    })
}

/// A new manager reporting to the shared delegate (main thread).
fn new_manager() -> Id<AnyObject> {
    let delegate = delegate();
    // SAFETY: `alloc` / `init` of CLLocationManager on the main thread, then plain property setters.
    unsafe {
        let manager: Id<AnyObject> = msg_send_id![msg_send_id![class!(CLLocationManager), alloc], init];
        let _: () = msg_send![&*manager, setDelegate: &*delegate];
        manager
    }
}

fn configure(manager: &AnyObject, options: &LocationOptions) {
    let desired = match options.accuracy {
        Accuracy::Coarse => ACCURACY_KILOMETER,
        Accuracy::Balanced => ACCURACY_HUNDRED_METERS,
        Accuracy::High => ACCURACY_NAVIGATION,
    };
    let filter = if options.min_distance_m > 0.0 { f64::from(options.min_distance_m) } else { DISTANCE_FILTER_NONE };
    // SAFETY: plain property setters taking a CLLocationAccuracy / CLLocationDistance (double).
    unsafe {
        let _: () = msg_send![manager, setDesiredAccuracy: desired];
        let _: () = msg_send![manager, setDistanceFilter: filter];
    }
}

/// A `CLLocation` as a [`Position`].
fn position_of(location: &AnyObject) -> Option<Position> {
    // SAFETY: plain property reads on a CLLocation / NSDate.
    unsafe {
        let coordinate: Coordinate = msg_send![location, coordinate];
        let accuracy: f64 = msg_send![location, horizontalAccuracy];
        let altitude: f64 = msg_send![location, altitude];
        let vertical: f64 = msg_send![location, verticalAccuracy];
        let course: f64 = msg_send![location, course];
        let speed: f64 = msg_send![location, speed];
        let date: Id<AnyObject> = msg_send_id![location, timestamp];
        let seconds: f64 = msg_send![&*date, timeIntervalSince1970];
        // A negative vertical accuracy means the altitude is not valid.
        let altitude = if vertical >= 0.0 { altitude } else { f64::NAN };
        Position::from_raw(coordinate.latitude, coordinate.longitude, accuracy, altitude, course, speed, (seconds * 1000.0) as i64)
    }
}

fn permission_of(status: i32) -> Permission {
    match status {
        0 => Permission::NotDetermined,
        3 | 4 => Permission::Granted,
        // 1 restricted, 2 denied.
        _ => Permission::Denied,
    }
}

fn current_permission() -> Permission {
    // SAFETY: `+[CLLocationManager authorizationStatus]` takes no argument and is safe from any thread.
    let status: i32 = unsafe { msg_send![class!(CLLocationManager), authorizationStatus] };
    permission_of(status)
}

fn require_permission() -> Result<(), PlatformError> {
    match current_permission() {
        Permission::Granted => Ok(()),
        _ => Err(PlatformError::PermissionDenied("location")),
    }
}

/// The session `manager` belongs to.
fn session_id(manager: &AnyObject) -> Option<u64> {
    let ptr: *const AnyObject = manager;
    SESSIONS.with(|s| s.borrow().iter().find(|(_, v)| std::ptr::eq(&*v.manager, ptr)).map(|(id, _)| *id))
}

fn release(session: &Session) {
    // SAFETY: stopping updates and clearing the delegate of a manager this module created, on the main thread.
    unsafe {
        let _: () = msg_send![&*session.manager, stopUpdatingLocation];
        let none: Option<&AnyObject> = None;
        let _: () = msg_send![&*session.manager, setDelegate: none];
    }
}

fn on_locations(manager: &AnyObject, locations: &AnyObject) {
    let Some(id) = session_id(manager) else { return };
    // SAFETY: NSArray reads.
    let positions: Vec<Position> = unsafe {
        let count: usize = msg_send![locations, count];
        (0..count)
            .filter_map(|i| {
                let location: Id<AnyObject> = msg_send_id![locations, objectAtIndex: i];
                position_of(&location)
            })
            .collect()
    };
    let Some(last) = positions.last().copied() else { return };
    // The callbacks run outside the borrow of SESSIONS: they may start or stop requests themselves.
    let one_shot = SESSIONS.with(|s| {
        let mut sessions = s.borrow_mut();
        match sessions.get_mut(&id).map(|v| &mut v.kind) {
            Some(Kind::OneShot(done)) => done.take().map(|d| (d, sessions.remove(&id))),
            _ => None,
        }
    });
    if let Some((done, session)) = one_shot {
        if let Some(session) = session {
            release(&session);
        }
        return done(Ok(last));
    }
    for position in positions {
        with_watch(id, |callback| callback(Ok(position)));
    }
}

/// Run `f` on the callback of watch `id`, taken out of the table while it runs.
fn with_watch(id: u64, f: impl FnOnce(&mut WatchCallback)) {
    let taken = SESSIONS.with(|s| {
        let mut sessions = s.borrow_mut();
        let session = sessions.get_mut(&id)?;
        match &mut session.kind {
            Kind::Watch(callback) => Some(std::mem::replace(callback, Box::new(|_| {}))),
            Kind::OneShot(_) => None,
        }
    });
    if let Some(mut callback) = taken {
        f(&mut callback);
        SESSIONS.with(|s| {
            if let Some(Session { kind: Kind::Watch(slot), .. }) = s.borrow_mut().get_mut(&id) {
                *slot = callback;
            }
        });
    }
}

fn on_error(manager: &AnyObject, code: isize) {
    let Some(id) = session_id(manager) else { return };
    let error = if code == ERROR_DENIED {
        PlatformError::PermissionDenied("location")
    } else {
        PlatformError::Unavailable("no position could be determined")
    };
    let one_shot = SESSIONS.with(|s| {
        let mut sessions = s.borrow_mut();
        match sessions.get_mut(&id).map(|v| &mut v.kind) {
            Some(Kind::OneShot(done)) => done.take().map(|d| (d, sessions.remove(&id))),
            _ => None,
        }
    });
    if let Some((done, session)) = one_shot {
        if let Some(session) = session {
            release(&session);
        }
        return done(Err(error));
    }
    // A watch survives a momentary "location unknown"; any other error is reported and the watch keeps running.
    if code != ERROR_LOCATION_UNKNOWN {
        with_watch(id, |callback| callback(Err(error)));
    }
}

fn on_permission_changed() {
    let state = current_permission();
    if state == Permission::NotDetermined {
        return;
    }
    let waiters = WAITERS.with(|w| std::mem::take(&mut *w.borrow_mut()));
    for done in waiters {
        done(Ok(state));
    }
}

fn stop_session(id: u64) {
    if let Some(session) = SESSIONS.with(|s| s.borrow_mut().remove(&id)) {
        release(&session);
    }
}

pub struct IosLocator;

impl Locator for IosLocator {
    fn permission(&self) -> Result<Permission, PlatformError> {
        Ok(current_permission())
    }

    fn request_permission(&self, done: PermissionDone) {
        let state = current_permission();
        if state != Permission::NotDetermined {
            return done(Ok(state));
        }
        run_on_main(move || {
            WAITERS.with(|w| w.borrow_mut().push(done));
            PROMPT.with(|p| {
                let mut prompt = p.borrow_mut();
                let manager = prompt.get_or_insert_with(new_manager);
                // SAFETY: `-[CLLocationManager requestWhenInUseAuthorization]` on the main thread.
                unsafe {
                    let _: () = msg_send![&**manager, requestWhenInUseAuthorization];
                }
            });
        });
    }

    fn current(&self, options: LocationOptions, done: PositionDone) {
        if let Err(e) = require_permission() {
            return done(Err(e));
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        run_on_main(move || {
            let manager = new_manager();
            configure(&manager, &options);
            if !options.max_age.is_zero() {
                // SAFETY: `-[CLLocationManager location]` is the last fix, nil when there is none.
                let cached: Option<Id<AnyObject>> = unsafe { msg_send_id![&*manager, location] };
                let fresh = cached.and_then(|l| position_of(&l)).filter(|p| {
                    SystemTime::now().duration_since(p.timestamp).map(|age| age <= options.max_age).unwrap_or(false)
                });
                if let Some(position) = fresh {
                    return done(Ok(position));
                }
            }
            // SAFETY: `-[CLLocationManager requestLocation]` delivers one fix (or an error) to the delegate.
            unsafe {
                let _: () = msg_send![&*manager, requestLocation];
            }
            SESSIONS.with(|s| s.borrow_mut().insert(id, Session { manager, kind: Kind::OneShot(Some(done)) }));
            let timeout = options.timeout;
            std::thread::spawn(move || {
                std::thread::sleep(timeout);
                run_on_main(move || {
                    let expired = SESSIONS.with(|s| s.borrow_mut().remove(&id));
                    if let Some(Session { manager, kind: Kind::OneShot(Some(done)) }) = expired {
                        release(&Session { manager, kind: Kind::OneShot(None) });
                        done(Err(PlatformError::Timeout));
                    }
                });
            });
        });
    }

    fn watch(&self, options: LocationOptions, mut callback: WatchCallback) -> WatchHandle {
        if let Err(e) = require_permission() {
            callback(Err(e));
            return WatchHandle::inert();
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        run_on_main(move || {
            let manager = new_manager();
            configure(&manager, &options);
            // SAFETY: `-[CLLocationManager startUpdatingLocation]` on the main thread.
            unsafe {
                let _: () = msg_send![&*manager, startUpdatingLocation];
            }
            SESSIONS.with(|s| s.borrow_mut().insert(id, Session { manager, kind: Kind::Watch(callback) }));
        });
        WatchHandle::new(move || run_on_main(move || stop_session(id)))
    }
}

