//! The Linux media overlay: an MPRIS player on the session bus
//! (<https://specifications.freedesktop.org/mpris-spec/latest/>), which the
//! desktop's media controls and media keys use. Artwork is not exported
//! (the shell would fetch the image itself, outside the browser's network
//! stack).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustomium_renderer::protocol::MediaSessionInfo;
use zbus::blocking::{Connection, connection};
use zbus::interface;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

const PATH: &str = "/org/mpris/MediaPlayer2";

struct Root;

#[interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {}
    fn quit(&self) {}
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn identity(&self) -> String {
        "rustOmium".into()
    }
    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        "rustomium".into()
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Player {
    /// The tab shown (0: none).
    tab: Arc<AtomicU64>,
    waker: rustomium_renderer::Waker,
    info: MediaSessionInfo,
    /// Changes with every new track (title), for `mpris:trackid`.
    track: u64,
}

impl Player {
    fn act(&self, action: &str, offset: Option<f64>, time: Option<f64>) {
        let tab = self.tab.load(Ordering::Acquire);
        if tab != 0 {
            super::push_action(tab, (action.into(), offset, time), &self.waker);
        }
    }

    fn has(&self, action: &str) -> bool {
        self.info.actions.iter().any(|a| a == action)
    }
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn next(&self) {
        self.act("nexttrack", None, None);
    }
    fn previous(&self) {
        self.act("previoustrack", None, None);
    }
    fn pause(&self) {
        self.act("pause", None, None);
    }
    fn play_pause(&self) {
        let a = if self.info.playback == "playing" {
            "pause"
        } else {
            "play"
        };
        self.act(a, None, None);
    }
    fn stop(&self) {
        self.act("stop", None, None);
    }
    fn play(&self) {
        self.act("play", None, None);
    }
    /// `offset` in microseconds.
    fn seek(&self, offset: i64) {
        let seconds = offset as f64 / 1e6;
        if seconds >= 0.0 {
            self.act("seekforward", Some(seconds), None);
        } else {
            self.act("seekbackward", Some(-seconds), None);
        }
    }
    fn set_position(&self, _track_id: ObjectPath<'_>, position: i64) {
        self.act("seekto", None, Some(position as f64 / 1e6));
    }
    fn open_uri(&self, _uri: String) {}

    #[zbus(property)]
    fn playback_status(&self) -> String {
        match self.info.playback.as_str() {
            "playing" => "Playing",
            "paused" => "Paused",
            _ => "Stopped",
        }
        .into()
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        self.info.position.map_or(1.0, |p| p.1)
    }
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn volume(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        let mut m = HashMap::new();
        let mut put = |k: &str, v: Value<'_>| {
            if let Ok(v) = OwnedValue::try_from(v) {
                m.insert(k.to_owned(), v);
            }
        };
        let id = format!("/org/rustomium/track/{}", self.track);
        if let Ok(p) = ObjectPath::try_from(id.as_str()) {
            put("mpris:trackid", Value::from(p));
        }
        if let Some(t) = &self.info.title {
            put("xesam:title", Value::from(t.as_str()));
        }
        if !self.info.artist.is_empty() {
            put("xesam:artist", Value::from(vec![self.info.artist.as_str()]));
        }
        if !self.info.album.is_empty() {
            put("xesam:album", Value::from(self.info.album.as_str()));
        }
        if let Some((d, _, _)) = self.info.position
            && d.is_finite()
        {
            put("mpris:length", Value::from((d * 1e6) as i64));
        }
        m
    }
    /// Microseconds (read when asked; not signalled).
    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        self.info.position.map_or(0, |p| (p.2 * 1e6) as i64)
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.has("nexttrack")
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.has("previoustrack")
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.tab.load(Ordering::Acquire) != 0
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.tab.load(Ordering::Acquire) != 0
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.has("seekto") || self.has("seekforward") || self.has("seekbackward")
    }
    #[zbus(property(emits_changed_signal = "const"))]
    fn can_control(&self) -> bool {
        true
    }
}

pub(super) struct Overlay {
    conn: Connection,
    tab: Arc<AtomicU64>,
}

impl Overlay {
    pub(super) fn new(waker: rustomium_renderer::Waker) -> Option<Overlay> {
        let tab = Arc::new(AtomicU64::new(0));
        let player = Player {
            tab: tab.clone(),
            waker,
            info: MediaSessionInfo::default(),
            track: 0,
        };
        let name = format!("org.mpris.MediaPlayer2.rustomium.instance{}", std::process::id());
        // No session bus (a headless machine): no overlay.
        let conn = connection::Builder::session()
            .ok()?
            .name(name)
            .ok()?
            .serve_at(PATH, Root)
            .ok()?
            .serve_at(PATH, player)
            .ok()?
            .build()
            .ok()?;
        Some(Overlay { conn, tab })
    }

    fn set(&self, tab: u64, info: MediaSessionInfo) -> zbus::Result<()> {
        self.tab.store(tab, Ordering::Release);
        let iface = self
            .conn
            .object_server()
            .interface::<_, Player>(PATH)?;
        {
            let mut p = iface.get_mut();
            if p.info.title != info.title {
                p.track += 1;
            }
            p.info = info;
        }
        let p = iface.get();
        let e = iface.signal_emitter();
        zbus::block_on(async {
            p.playback_status_changed(e).await?;
            p.metadata_changed(e).await?;
            p.rate_changed(e).await?;
            p.can_go_next_changed(e).await?;
            p.can_go_previous_changed(e).await?;
            p.can_play_changed(e).await?;
            p.can_pause_changed(e).await?;
            p.can_seek_changed(e).await
        })
    }

    pub(super) fn show(&self, tab: u64, info: &MediaSessionInfo) {
        let _ = self.set(tab, info.clone());
    }

    pub(super) fn hide(&self) {
        let _ = self.set(0, MediaSessionInfo::default());
    }
}
