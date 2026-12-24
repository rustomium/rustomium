//! The position for the Geolocation API
//! (<https://w3c.github.io/geolocation/>), from the operating system only
//! (Windows: Windows.Devices.Geolocation; Linux: GeoClue on the system bus;
//! elsewhere there is none): never from a service on the network of our
//! own. A thread reads it while a page that has the permission waits for one
//! (`PageRequest::Geolocation`). DevTools can put another in its place
//! (`Emulation.setGeolocationOverride`); then the system is not asked.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustomium_bindings::geolocation::{GeoError, GeoPosition};

/// A reading of the position.
pub(crate) type Reading = Result<GeoPosition, GeoError>;

/// How often the position is read while a page watches it.
const PERIOD: Duration = Duration::from_secs(2);
/// The same when no page asked for high accuracy.
const PERIOD_LOW: Duration = Duration::from_secs(10);

/// A page that waits: its tab and its renderer (a frame's own).
type Page = (u64, u64);

struct Reader {
    /// Reads again now (`true`: with high accuracy). The thread ends when
    /// this is dropped.
    ask: Sender<bool>,
    readings: Arc<Mutex<Vec<Reading>>>,
}

#[derive(Default)]
struct State {
    waiting: HashMap<Page, bool>,
    reader: Option<Reader>,
    /// By tab (`Err`: DevTools says there is no position).
    overrides: HashMap<u64, Reading>,
    /// Overridden positions to send.
    ready: Vec<(Page, Reading)>,
}

thread_local! {
    // The UI thread's.
    static STATE: RefCell<State> = RefCell::new(State::default());
}

impl State {
    /// Starts, asks or stops the reader for the pages that wait.
    fn update(&mut self, ask: bool, waker: Option<&rustomium_renderer::Waker>) {
        let mut real = self
            .waiting
            .iter()
            .filter(|((tab, _), _)| !self.overrides.contains_key(tab))
            .map(|(_, high)| *high)
            .peekable();
        if real.peek().is_none() {
            self.reader = None;
            return;
        }
        let high = real.any(|h| h);
        if self.reader.is_none()
            && let Some(w) = waker
        {
            self.reader = start(w.clone());
        } else if !ask {
            return;
        }
        if let Some(r) = &self.reader {
            let _ = r.ask.send(high);
        }
    }
}

/// The page of `renderer` in tab `tab` waits for a position (`active`) or
/// no longer does. The caller checked its permission.
pub(crate) fn watch(
    tab: u64,
    renderer: u64,
    active: bool,
    high: bool,
    waker: &rustomium_renderer::Waker,
) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let page = (tab, renderer);
        if active {
            st.waiting.insert(page, high);
            if let Some(o) = st.overrides.get(&tab).cloned() {
                st.ready.push((page, o));
                waker();
            }
        } else {
            st.waiting.remove(&page);
        }
        st.update(active, Some(waker));
    });
}

/// Tab `tab` navigated: its next document asks again.
pub(crate) fn navigated(tab: u64) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.waiting.retain(|(t, _), _| *t != tab);
        st.ready.retain(|((t, _), _)| *t != tab);
        st.update(false, None);
    });
}

/// Tab `tab` closed.
pub(crate) fn tab_gone(tab: u64) {
    navigated(tab);
    STATE.with(|s| s.borrow_mut().overrides.remove(&tab));
}

/// DevTools' `Emulation.setGeolocationOverride` (`None`: cleared).
pub(crate) fn set_override(tab: u64, reading: Option<Reading>) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        match reading {
            Some(r) => {
                let pages: Vec<Page> = st.waiting.keys().copied().collect();
                for page in pages.into_iter().filter(|(t, _)| *t == tab) {
                    st.ready.push((page, r.clone()));
                }
                st.overrides.insert(tab, r);
            }
            None => {
                st.overrides.remove(&tab);
            }
        }
        st.update(true, None);
    });
}

/// The positions to send: (tab, renderer, position).
pub(crate) fn poll() -> Vec<(u64, u64, Reading)> {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let mut out: Vec<(Page, Reading)> = std::mem::take(&mut st.ready);
        let new = st.reader.as_ref().and_then(|r| {
            let mut list = r.readings.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *list).pop()
        });
        if let Some(reading) = new {
            for page in st.waiting.keys() {
                if !st.overrides.contains_key(&page.0) {
                    out.push((*page, reading.clone()));
                }
            }
        }
        out.into_iter().map(|((t, r), p)| (t, r, p)).collect()
    })
}

fn start(waker: rustomium_renderer::Waker) -> Option<Reader> {
    let (ask, asked) = channel();
    let readings = Arc::new(Mutex::new(Vec::new()));
    let out = readings.clone();
    std::thread::Builder::new()
        .name("rustomium-geolocation".into())
        .spawn(move || run(&asked, &out, &waker))
        .ok()?;
    Some(Reader { ask, readings })
}

fn run(asked: &Receiver<bool>, out: &Mutex<Vec<Reading>>, waker: &rustomium_renderer::Waker) {
    let Ok(mut high) = asked.recv() else { return };
    let mut source = os::Source::open();
    loop {
        // (The newest request says how.)
        while let Ok(h) = asked.try_recv() {
            high = h;
        }
        let reading = match &mut source {
            Ok(s) => s.read(high),
            Err(e) => Err(*e),
        };
        let failed = reading.is_err();
        out.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(reading);
        waker();
        match asked.recv_timeout(if high { PERIOD } else { PERIOD_LOW }) {
            Ok(h) => {
                high = h;
                if failed {
                    // The user may have changed the system's settings.
                    source = os::Source::open();
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(windows)]
mod os {
    use rustomium_bindings::geolocation::{GeoError, GeoPosition};
    use windows::Devices::Geolocation::{GeolocationAccessStatus, Geolocator, PositionAccuracy};
    use windows::Foundation::{IReference, TimeSpan};

    pub(super) struct Source(Geolocator);

    /// Between 1601 (`DateTime`) and 1970, in ms.
    const EPOCH_MS: f64 = 11_644_473_600_000.0;

    impl Source {
        pub(super) fn open() -> Result<Source, GeoError> {
            let status = Geolocator::RequestAccessAsync()
                .and_then(|a| a.join())
                .map_err(|_| GeoError::Unavailable)?;
            if status == GeolocationAccessStatus::Denied {
                return Err(GeoError::Denied);
            }
            Geolocator::new()
                .map(Source)
                .map_err(|_| GeoError::Unavailable)
        }

        pub(super) fn read(&mut self, high: bool) -> super::Reading {
            self.position(high).map_err(|_| GeoError::Unavailable)
        }

        fn position(&self, high: bool) -> windows::core::Result<GeoPosition> {
            let seconds = |s: i64| TimeSpan {
                Duration: s * 10_000_000,
            };
            self.0.SetDesiredAccuracy(if high {
                PositionAccuracy::High
            } else {
                PositionAccuracy::Default
            })?;
            let c = self
                .0
                .GetGeopositionAsyncWithAgeAndTimeout(seconds(1), seconds(20))?
                .join()?
                .Coordinate()?;
            let p = c.Point()?.Position()?;
            // (A missing value is an error or not a number.)
            let value = |v: windows::core::Result<IReference<f64>>| {
                v.and_then(|v| v.Value()).ok().filter(|v| v.is_finite())
            };
            let altitude_accuracy = value(c.AltitudeAccuracy());
            Ok(GeoPosition {
                latitude: p.Latitude,
                longitude: p.Longitude,
                accuracy: c.Accuracy()?,
                altitude: altitude_accuracy.map(|_| p.Altitude),
                altitude_accuracy,
                heading: value(c.Heading()),
                speed: value(c.Speed()),
                timestamp: c.Timestamp()?.UniversalTime as f64 / 10_000.0 - EPOCH_MS,
            })
        }
    }
}

#[cfg(target_os = "linux")]
mod os {
    use std::time::{Duration, Instant, SystemTime};

    use rustomium_bindings::geolocation::{GeoError, GeoPosition};
    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::OwnedObjectPath;

    const SERVICE: &str = "org.freedesktop.GeoClue2";
    /// GeoClue's `GCLUE_ACCURACY_LEVEL_*`.
    const CITY: u32 = 4;
    const EXACT: u32 = 8;
    /// How long the first position may take.
    const FIRST: Duration = Duration::from_secs(20);

    pub(super) struct Source {
        client: Proxy<'static>,
        conn: Connection,
        high: Option<bool>,
    }

    fn error(e: &zbus::Error) -> GeoError {
        match e {
            zbus::Error::MethodError(name, ..) if name.as_str().ends_with("AccessDenied") => {
                GeoError::Denied
            }
            _ => GeoError::Unavailable,
        }
    }

    impl Source {
        pub(super) fn open() -> Result<Source, GeoError> {
            Self::connect().map_err(|e| error(&e))
        }

        fn connect() -> zbus::Result<Source> {
            let conn = Connection::system()?;
            let manager = Proxy::new(
                &conn,
                SERVICE,
                "/org/freedesktop/GeoClue2/Manager",
                "org.freedesktop.GeoClue2.Manager",
            )?;
            let path: OwnedObjectPath = manager.call("GetClient", &())?;
            let client = Proxy::new(&conn, SERVICE, path, "org.freedesktop.GeoClue2.Client")?;
            client.set_property("DesktopId", "rustomium")?;
            Ok(Source {
                client,
                conn,
                high: None,
            })
        }

        pub(super) fn read(&mut self, high: bool) -> super::Reading {
            self.position(high).map_err(|e| error(&e))
        }

        fn position(&mut self, high: bool) -> zbus::Result<GeoPosition> {
            if self.high != Some(high) {
                if self.high.is_some() {
                    self.client.call::<_, _, ()>("Stop", &())?;
                }
                let level = if high { EXACT } else { CITY };
                self.client.set_property("RequestedAccuracyLevel", level)?;
                self.client.call::<_, _, ()>("Start", &())?;
                self.high = Some(high);
            }
            let start = Instant::now();
            let location: OwnedObjectPath = loop {
                // (`/` until there is one.)
                let path: OwnedObjectPath = self.client.get_property("Location")?;
                if path.as_str() != "/" {
                    break path;
                }
                if start.elapsed() > FIRST {
                    return Err(zbus::Error::Failure("no position".into()));
                }
                std::thread::sleep(Duration::from_millis(200));
            };
            let l = Proxy::new(
                &self.conn,
                SERVICE,
                location,
                "org.freedesktop.GeoClue2.Location",
            )?;
            // Unknown: the lowest number (altitude), negative (the others).
            let known = |name: &str, least: f64| {
                l.get_property::<f64>(name)
                    .ok()
                    .filter(|v| v.is_finite() && *v >= least)
            };
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
            let timestamp = l
                .get_property::<(u64, u64)>("Timestamp")
                .map_or(now, |(s, us)| s as f64 * 1000.0 + us as f64 / 1000.0);
            Ok(GeoPosition {
                latitude: l.get_property("Latitude")?,
                longitude: l.get_property("Longitude")?,
                accuracy: l.get_property("Accuracy")?,
                altitude: known("Altitude", -20_000.0),
                altitude_accuracy: None,
                heading: known("Heading", 0.0),
                speed: known("Speed", 0.0),
                timestamp,
            })
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod os {
    use rustomium_bindings::geolocation::GeoError;

    pub(super) struct Source;

    impl Source {
        pub(super) fn open() -> Result<Source, GeoError> {
            Err(GeoError::Unavailable)
        }

        pub(super) fn read(&mut self, _high: bool) -> super::Reading {
            Err(GeoError::Unavailable)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_override_answers_the_pages_of_its_tab_only() {
        let waker: rustomium_renderer::Waker = Arc::new(|| {});
        let here = GeoPosition {
            latitude: 1.0,
            longitude: 2.0,
            accuracy: 3.0,
            ..GeoPosition::default()
        };
        set_override(7, Some(Ok(here.clone())));
        set_override(8, Some(Err(GeoError::Unavailable)));
        // (The system is not asked: no reader.)
        watch(7, 1, true, false, &waker);
        watch(8, 2, true, true, &waker);
        assert!(STATE.with(|s| s.borrow().reader.is_none()));
        let got = poll();
        assert_eq!(got.len(), 2);
        assert!(got.contains(&(7, 1, Ok(here.clone()))));
        assert!(got.contains(&(8, 2, Err(GeoError::Unavailable))));
        assert!(poll().is_empty());
        // A new override reaches the page that watches.
        let there = GeoPosition {
            latitude: 5.0,
            ..here
        };
        set_override(7, Some(Ok(there.clone())));
        assert_eq!(poll(), vec![(7, 1, Ok(there))]);
        navigated(7);
        tab_gone(8);
        set_override(7, Some(Err(GeoError::Unavailable)));
        assert!(poll().is_empty());
        tab_gone(7);
    }
}
