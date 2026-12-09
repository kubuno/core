//! Geolocation: the device position, once or continuously.
//!
//! Flow: ask [`permission`]; if it is [`Permission::NotDetermined`] call [`request_permission`] (the system prompt is
//! answered through its `done` callback); then [`current_position`] for one fix or [`watch`] for a stream of fixes.
//! Reading a position never shows the permission prompt by itself: without the permission it fails with
//! [`PlatformError::PermissionDenied`].
//!
//! Callbacks run on an unspecified thread (on Android the Java main thread, on iOS the main run loop): keep them
//! short and hand the result to the UI thread with `post_ui`. The blocking [`current_position`] must therefore not be
//! called from the UI thread; [`current_position_async`] can.
//!
//! Errors: [`PlatformError::Unsupported`] (no location hardware or no implementation installed),
//! [`PlatformError::PermissionDenied`], [`PlatformError::Unavailable`] (location services switched off) and
//! [`PlatformError::Timeout`] (no fix within [`LocationOptions::timeout`]).

use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use crate::notify::Permission;
use crate::{PlatformError, Slot};

const MIN_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_INTERVAL: Duration = Duration::from_secs(3600);
/// How long past its own timeout the blocking call waits for a shell that forgot to answer.
const GRACE: Duration = Duration::from_secs(5);

/// How precise a position must be (the more precise, the more battery it costs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Accuracy {
    /// Network / cell based, roughly a few hundred metres to kilometres; also what a "approximate location"
    /// permission grant gives.
    Coarse,
    /// A few tens of metres (the default).
    #[default]
    Balanced,
    /// The best the device can do (GPS): navigation.
    High,
}

impl Accuracy {
    /// The horizontal accuracy radius, in metres, from which a fix is good enough to stop waiting for a better one (a
    /// one-shot request on a shell that must pick the fix itself).
    pub fn good_enough_m(self) -> f64 {
        match self {
            Accuracy::Coarse => f64::INFINITY,
            Accuracy::Balanced => 200.0,
            Accuracy::High => 50.0,
        }
    }
}

/// What a position request asks for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LocationOptions {
    pub accuracy: Accuracy,
    /// One-shot: how long to wait for a fix (1 s to 5 min). For a watch it bounds nothing.
    pub timeout: Duration,
    /// One-shot: a cached fix not older than this may be returned at once (zero: always take a fresh one).
    pub max_age: Duration,
    /// Watch: the minimum time between two updates (a hint the OS may round).
    pub min_interval: Duration,
    /// Watch: the minimum distance, in metres, between two updates (zero: no filter).
    pub min_distance_m: f32,
}

impl Default for LocationOptions {
    fn default() -> Self {
        Self {
            accuracy: Accuracy::Balanced,
            timeout: Duration::from_secs(15),
            max_age: Duration::ZERO,
            min_interval: Duration::from_secs(1),
            min_distance_m: 0.0,
        }
    }
}

impl LocationOptions {
    /// Navigation preset: best accuracy, an update every second.
    pub fn high() -> Self {
        Self { accuracy: Accuracy::High, ..Self::default() }
    }

    /// The options checked: bounded timeout and interval, a finite non-negative distance.
    pub fn validated(self) -> Result<Self, PlatformError> {
        if self.timeout < MIN_TIMEOUT || self.timeout > MAX_TIMEOUT {
            return Err(PlatformError::Invalid("the location timeout must be between 1 s and 5 min".into()));
        }
        if self.min_interval > MAX_INTERVAL || self.max_age > MAX_INTERVAL {
            return Err(PlatformError::Invalid("a location interval or age is limited to 1 hour".into()));
        }
        if !self.min_distance_m.is_finite() || self.min_distance_m < 0.0 {
            return Err(PlatformError::Invalid("the minimum distance must be a finite, non-negative number".into()));
        }
        Ok(self)
    }
}

/// A position fix.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Position {
    /// WGS84 degrees, -90 to 90.
    pub latitude: f64,
    /// WGS84 degrees, -180 to 180.
    pub longitude: f64,
    /// Horizontal accuracy radius in metres; `f64::INFINITY` when the OS does not say.
    pub accuracy_m: f64,
    pub altitude_m: Option<f64>,
    /// Direction of travel in degrees clockwise from true north, `[0, 360)`.
    pub heading_deg: Option<f64>,
    pub speed_mps: Option<f64>,
    /// When the fix was taken.
    pub timestamp: SystemTime,
}

impl Position {
    /// Whether the coordinates are real (finite and in range).
    pub fn is_valid(&self) -> bool {
        self.latitude.is_finite()
            && self.longitude.is_finite()
            && (-90.0..=90.0).contains(&self.latitude)
            && (-180.0..=180.0).contains(&self.longitude)
    }

    /// For the shells: build a position from raw OS values, where an unknown value is NaN or negative (as the OSes
    /// report them). `None` when the coordinates are not valid.
    pub fn from_raw(
        latitude: f64,
        longitude: f64,
        accuracy_m: f64,
        altitude_m: f64,
        heading_deg: f64,
        speed_mps: f64,
        unix_ms: i64,
    ) -> Option<Self> {
        let timestamp = u64::try_from(unix_ms).ok().map(|ms| UNIX_EPOCH + Duration::from_millis(ms)).unwrap_or_else(SystemTime::now);
        let position = Self {
            latitude,
            longitude,
            accuracy_m: if accuracy_m.is_finite() && accuracy_m >= 0.0 { accuracy_m } else { f64::INFINITY },
            altitude_m: altitude_m.is_finite().then_some(altitude_m),
            heading_deg: (heading_deg.is_finite() && heading_deg >= 0.0).then(|| heading_deg.rem_euclid(360.0)),
            speed_mps: (speed_mps.is_finite() && speed_mps >= 0.0).then_some(speed_mps),
            timestamp,
        };
        position.is_valid().then_some(position)
    }
}

/// What the locator calls with a one-shot position.
pub type PositionDone = Box<dyn FnOnce(Result<Position, PlatformError>) + Send>;
/// What the locator calls with the answer to a permission request.
pub type PermissionDone = Box<dyn FnOnce(Result<Permission, PlatformError>) + Send>;
/// What a watch calls for every fix (and once with an error if it cannot run).
pub type WatchCallback = Box<dyn FnMut(Result<Position, PlatformError>) + Send>;

/// A running watch: updates flow until it is stopped or dropped.
#[must_use = "dropping the handle stops the watch"]
pub struct WatchHandle {
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl WatchHandle {
    /// A handle that runs `stop` once, when the watch is stopped or the handle dropped.
    pub fn new(stop: impl FnOnce() + Send + 'static) -> Self {
        Self { stop: Some(Box::new(stop)) }
    }

    /// A handle of a watch that never started (its error went to the callback).
    pub fn inert() -> Self {
        Self { stop: None }
    }

    /// Stop the watch now (also done on drop).
    pub fn stop(mut self) {
        self.run_stop();
    }

    fn run_stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.run_stop();
    }
}

/// The device location services. Implemented by the shells.
pub trait Locator: Send + Sync {
    /// Whether this device can locate itself at all (an app hides its "my position" button otherwise).
    fn available(&self) -> bool {
        true
    }
    /// The current permission.
    fn permission(&self) -> Result<Permission, PlatformError>;
    /// Show the system permission prompt if the user was not asked yet; `done` gets the resulting permission (at once
    /// when no prompt is needed).
    fn request_permission(&self, done: PermissionDone);
    /// One fix, within `options.timeout`; call `done` exactly once. Options are already validated.
    fn current(&self, options: LocationOptions, done: PositionDone);
    /// Start a continuous watch. Fixes go to `callback` until the returned handle is stopped or dropped; an error
    /// (location switched off, permission revoked) may arrive in between, and a watch that cannot start reports one error
    /// and nothing else. Options are already validated.
    fn watch(&self, options: LocationOptions, callback: WatchCallback) -> WatchHandle;
}

/// The locator of a platform that cannot locate: every request fails with [`PlatformError::Unsupported`].
pub struct UnsupportedLocator(pub &'static str);

impl Locator for UnsupportedLocator {
    fn available(&self) -> bool {
        false
    }
    fn permission(&self) -> Result<Permission, PlatformError> {
        Err(PlatformError::Unsupported(self.0))
    }
    fn request_permission(&self, done: PermissionDone) {
        done(Err(PlatformError::Unsupported(self.0)));
    }
    fn current(&self, _options: LocationOptions, done: PositionDone) {
        done(Err(PlatformError::Unsupported(self.0)));
    }
    fn watch(&self, _options: LocationOptions, mut callback: WatchCallback) -> WatchHandle {
        callback(Err(PlatformError::Unsupported(self.0)));
        WatchHandle::inert()
    }
}

type SharedCallback = Arc<Mutex<WatchCallback>>;

/// A locator answering from a script, for tests: set what the permission and the next one-shot answer are, and push
/// fixes to the running watches with [`ScriptedLocator::emit`].
pub struct ScriptedLocator {
    pub permission: Mutex<Permission>,
    /// What a permission request resolves to when the permission is not determined yet.
    pub on_request: Mutex<Permission>,
    /// The answer to the next one-shot request (`Unavailable` when unset).
    pub answer: Mutex<Option<Result<Position, PlatformError>>>,
    /// The options of every one-shot and watch request, in order.
    pub requests: Mutex<Vec<LocationOptions>>,
    watchers: Arc<Mutex<Vec<(u64, SharedCallback)>>>,
    next_id: Mutex<u64>,
}

impl Default for ScriptedLocator {
    fn default() -> Self {
        Self {
            permission: Mutex::new(Permission::Granted),
            on_request: Mutex::new(Permission::Granted),
            answer: Mutex::new(None),
            requests: Mutex::new(Vec::new()),
            watchers: Arc::new(Mutex::new(Vec::new())),
            next_id: Mutex::new(0),
        }
    }
}

impl ScriptedLocator {
    fn granted(&self) -> bool {
        *self.permission.lock().unwrap_or_else(|e| e.into_inner()) == Permission::Granted
    }

    /// Deliver `result` to every running watch.
    pub fn emit(&self, result: Result<Position, PlatformError>) {
        let list: Vec<SharedCallback> = self.watchers.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(_, c)| c.clone()).collect();
        for callback in list {
            (callback.lock().unwrap_or_else(|e| e.into_inner()))(result.clone());
        }
    }

    /// How many watches are running.
    pub fn active_watches(&self) -> usize {
        self.watchers.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl Locator for ScriptedLocator {
    fn permission(&self) -> Result<Permission, PlatformError> {
        Ok(*self.permission.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn request_permission(&self, done: PermissionDone) {
        let mut permission = self.permission.lock().unwrap_or_else(|e| e.into_inner());
        if *permission == Permission::NotDetermined {
            *permission = *self.on_request.lock().unwrap_or_else(|e| e.into_inner());
        }
        let now = *permission;
        drop(permission);
        done(Ok(now));
    }

    fn current(&self, options: LocationOptions, done: PositionDone) {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).push(options);
        if !self.granted() {
            return done(Err(PlatformError::PermissionDenied("location")));
        }
        done(self.answer.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or(Err(PlatformError::Unavailable("no fix scripted"))));
    }

    fn watch(&self, options: LocationOptions, mut callback: WatchCallback) -> WatchHandle {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).push(options);
        if !self.granted() {
            callback(Err(PlatformError::PermissionDenied("location")));
            return WatchHandle::inert();
        }
        let id = {
            let mut next = self.next_id.lock().unwrap_or_else(|e| e.into_inner());
            *next += 1;
            *next
        };
        self.watchers.lock().unwrap_or_else(|e| e.into_inner()).push((id, Arc::new(Mutex::new(callback))));
        let watchers = self.watchers.clone();
        WatchHandle::new(move || watchers.lock().unwrap_or_else(|e| e.into_inner()).retain(|(i, _)| *i != id))
    }
}

static SLOT: Slot<dyn Locator> = Slot::new();

/// Install the OS locator (the shell does it once, before the app's `setup`).
pub fn install(locator: Arc<dyn Locator>) {
    SLOT.set(locator);
}

fn current() -> Result<Arc<dyn Locator>, PlatformError> {
    SLOT.get().ok_or(PlatformError::Unsupported("no location service installed"))
}

/// Whether the device can locate itself (an app hides its "my position" button otherwise).
pub fn available() -> bool {
    SLOT.get().is_some_and(|l| l.available())
}

/// The current location permission.
pub fn permission() -> Result<Permission, PlatformError> {
    current()?.permission()
}

/// Show the system permission prompt when the user was not asked yet; `done` receives the resulting permission.
pub fn request_permission(done: impl FnOnce(Result<Permission, PlatformError>) + Send + 'static) {
    match current() {
        Ok(locator) => locator.request_permission(Box::new(done)),
        Err(e) => done(Err(e)),
    }
}

/// One position fix, delivered to `done` (once, on an unspecified thread).
pub fn current_position_async(options: LocationOptions, done: impl FnOnce(Result<Position, PlatformError>) + Send + 'static) {
    match options.validated().and_then(|o| current().map(|l| (l, o))) {
        Ok((locator, options)) => locator.current(options, Box::new(done)),
        Err(e) => done(Err(e)),
    }
}

/// One position fix, waiting for it: at most `options.timeout` plus a short grace. Do not call it from the UI thread
/// (use [`current_position_async`]).
pub fn current_position(options: LocationOptions) -> Result<Position, PlatformError> {
    let (tx, rx) = mpsc::channel();
    current_position_async(options, move |r| {
        let _ = tx.send(r);
    });
    rx.recv_timeout(options.timeout + GRACE).unwrap_or(Err(PlatformError::Timeout))
}

/// Watch the position: `callback` gets every fix until the returned handle is stopped or dropped. When the watch
/// cannot start (no permission, unsupported, bad options) the callback gets the error once and the handle is inert.
pub fn watch(options: LocationOptions, mut callback: impl FnMut(Result<Position, PlatformError>) + Send + 'static) -> WatchHandle {
    match options.validated().and_then(|o| current().map(|l| (l, o))) {
        Ok((locator, options)) => locator.watch(options, Box::new(callback)),
        Err(e) => {
            callback(Err(e));
            WatchHandle::inert()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The facade's locator is process-wide: the tests that install one run one at a time.
    static FACADE: Mutex<()> = Mutex::new(());

    fn fix(lat: f64) -> Position {
        Position::from_raw(lat, 2.35, 12.0, f64::NAN, 90.0, 1.5, 1_700_000_000_000).expect("valid")
    }

    #[test]
    fn options_are_validated() {
        assert!(LocationOptions::default().validated().is_ok());
        assert!(LocationOptions { timeout: Duration::from_millis(10), ..Default::default() }.validated().is_err());
        assert!(LocationOptions { timeout: Duration::from_secs(301), ..Default::default() }.validated().is_err());
        assert!(LocationOptions { min_distance_m: f32::NAN, ..Default::default() }.validated().is_err());
        assert!(LocationOptions { min_distance_m: -1.0, ..Default::default() }.validated().is_err());
        assert!(LocationOptions { min_interval: Duration::from_secs(7200), ..Default::default() }.validated().is_err());
        assert_eq!(LocationOptions::high().accuracy, Accuracy::High);
    }

    #[test]
    fn raw_values_are_normalised() {
        let p = Position::from_raw(48.85, 2.35, -1.0, f64::NAN, -1.0, -1.0, 1_700_000_000_000).expect("valid");
        assert_eq!((p.altitude_m, p.heading_deg, p.speed_mps), (None, None, None));
        assert!(p.accuracy_m.is_infinite());
        assert_eq!(p.timestamp, UNIX_EPOCH + Duration::from_millis(1_700_000_000_000));
        let q = Position::from_raw(48.85, 2.35, 5.0, 35.0, 365.0, 0.0, 0).expect("valid");
        assert_eq!((q.altitude_m, q.heading_deg, q.speed_mps, q.accuracy_m), (Some(35.0), Some(5.0), Some(0.0), 5.0));
        assert!(Position::from_raw(91.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0).is_none());
        assert!(Position::from_raw(0.0, f64::NAN, 1.0, 0.0, 0.0, 0.0, 0).is_none());
    }

    #[test]
    fn one_shot_goes_through_the_installed_locator() {
        let _guard = FACADE.lock().unwrap_or_else(|e| e.into_inner());
        let loc = Arc::new(ScriptedLocator::default());
        install(loc.clone());
        assert!(available());
        *loc.answer.lock().expect("lock") = Some(Ok(fix(48.0)));
        assert_eq!(current_position(LocationOptions::high()).expect("fix").latitude, 48.0);
        assert_eq!(current_position(LocationOptions::default()), Err(PlatformError::Unavailable("no fix scripted")));
        *loc.answer.lock().expect("lock") = Some(Err(PlatformError::Timeout));
        assert_eq!(current_position(LocationOptions::default()), Err(PlatformError::Timeout));
        // Bad options never reach the locator.
        let bad = LocationOptions { timeout: Duration::ZERO, ..Default::default() };
        assert!(matches!(current_position(bad), Err(PlatformError::Invalid(_))));
        assert_eq!(loc.requests.lock().expect("lock").len(), 3);
        *loc.permission.lock().expect("lock") = Permission::Denied;
        assert_eq!(current_position(LocationOptions::default()), Err(PlatformError::PermissionDenied("location")));
        install(Arc::new(UnsupportedLocator("none")));
        assert!(!available());
        assert!(matches!(current_position(LocationOptions::default()), Err(PlatformError::Unsupported(_))));
        assert!(matches!(permission(), Err(PlatformError::Unsupported(_))));
    }

    #[test]
    fn permission_request_resolves_not_determined() {
        let loc = Arc::new(ScriptedLocator::default());
        *loc.permission.lock().expect("lock") = Permission::NotDetermined;
        *loc.on_request.lock().expect("lock") = Permission::Denied;
        let (tx, rx) = mpsc::channel();
        loc.request_permission(Box::new(move |r| tx.send(r).expect("send")));
        assert_eq!(rx.recv().expect("answer"), Ok(Permission::Denied));
        assert_eq!(loc.permission(), Ok(Permission::Denied));
    }

    #[test]
    fn a_watch_streams_until_dropped() {
        let _guard = FACADE.lock().unwrap_or_else(|e| e.into_inner());
        let loc = Arc::new(ScriptedLocator::default());
        install(loc.clone());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let handle = watch(LocationOptions::high(), move |r| sink.lock().expect("lock").push(r.map(|p| p.latitude)));
        assert_eq!(loc.active_watches(), 1);
        loc.emit(Ok(fix(1.0)));
        loc.emit(Ok(fix(2.0)));
        drop(handle);
        assert_eq!(loc.active_watches(), 0);
        loc.emit(Ok(fix(3.0)));
        assert_eq!(*seen.lock().expect("lock"), vec![Ok(1.0), Ok(2.0)]);
        let second = watch(LocationOptions::default(), |_| {});
        second.stop();
        assert_eq!(loc.active_watches(), 0);
    }

    #[test]
    fn a_watch_that_cannot_start_reports_the_error_once() {
        let _guard = FACADE.lock().unwrap_or_else(|e| e.into_inner());
        let loc = Arc::new(ScriptedLocator::default());
        *loc.permission.lock().expect("lock") = Permission::Denied;
        install(loc.clone());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let _handle = watch(LocationOptions::default(), move |r| sink.lock().expect("lock").push(r.map(|p| p.latitude)));
        assert_eq!(*seen.lock().expect("lock"), vec![Err(PlatformError::PermissionDenied("location"))]);
        assert_eq!(loc.active_watches(), 0);
        let bad = LocationOptions { min_distance_m: -5.0, ..Default::default() };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let _h = watch(bad, move |r| sink.lock().expect("lock").push(r.is_err()));
        assert_eq!(*seen.lock().expect("lock"), vec![true]);
    }
}
