//! The Windows media overlay: the System Media Transport Controls (the
//! flyout of the volume keys, the lock screen, the taskbar's media
//! controls), which also receive the keyboard's media keys. Reached through
//! a `Windows.Media.Playback.MediaPlayer` whose own command handling is
//! off: that gives a desktop app its controls without a window handle.
//! Artwork is not shown (the OS would fetch the image itself, outside the
//! browser's network stack).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustomium_renderer::protocol::MediaSessionInfo;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Media::Playback::MediaPlayer;
use windows::Media::{
    MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
    SystemMediaTransportControls, SystemMediaTransportControlsButton,
    SystemMediaTransportControlsButtonPressedEventArgs,
    SystemMediaTransportControlsTimelineProperties,
};
use windows::core::HSTRING;

pub(super) struct Overlay {
    // Owns the controls (they go with it).
    _player: MediaPlayer,
    smtc: SystemMediaTransportControls,
    /// The tab shown (0: none).
    tab: Arc<AtomicU64>,
}

fn span(seconds: f64) -> TimeSpan {
    TimeSpan {
        // 100 ns ticks.
        Duration: (seconds.max(0.0) * 1e7) as i64,
    }
}

impl Overlay {
    pub(super) fn new(waker: rustomium_renderer::Waker) -> Option<Overlay> {
        let create = || -> windows::core::Result<Overlay> {
            let player = MediaPlayer::new()?;
            player.CommandManager()?.SetIsEnabled(false)?;
            let smtc = player.SystemMediaTransportControls()?;
            let tab = Arc::new(AtomicU64::new(0));
            let (t, w) = (tab.clone(), waker.clone());
            smtc.ButtonPressed(&TypedEventHandler::<
                SystemMediaTransportControls,
                SystemMediaTransportControlsButtonPressedEventArgs,
            >::new(move |_, args| {
                let button = args.ok()?.Button()?;
                let action = match button {
                    SystemMediaTransportControlsButton::Play => "play",
                    SystemMediaTransportControlsButton::Pause => "pause",
                    SystemMediaTransportControlsButton::Stop => "stop",
                    SystemMediaTransportControlsButton::Next => "nexttrack",
                    SystemMediaTransportControlsButton::Previous => "previoustrack",
                    SystemMediaTransportControlsButton::FastForward => "seekforward",
                    SystemMediaTransportControlsButton::Rewind => "seekbackward",
                    _ => return Ok(()),
                };
                let tab = t.load(Ordering::Acquire);
                if tab != 0 {
                    super::push_action(tab, (action.into(), None, None), &w);
                }
                Ok(())
            }))?;
            let (t, w) = (tab.clone(), waker);
            smtc.PlaybackPositionChangeRequested(&TypedEventHandler::<
                SystemMediaTransportControls,
                PlaybackPositionChangeRequestedEventArgs,
            >::new(move |_, args| {
                let at = args.ok()?.RequestedPlaybackPosition()?.Duration as f64 / 1e7;
                let tab = t.load(Ordering::Acquire);
                if tab != 0 {
                    super::push_action(tab, ("seekto".into(), None, Some(at)), &w);
                }
                Ok(())
            }))?;
            Ok(Overlay {
                _player: player,
                smtc,
                tab,
            })
        };
        // Missing on editions without the media stack (N editions without
        // the Media Feature Pack): no overlay then.
        create().ok()
    }

    pub(super) fn show(&self, tab: u64, info: &MediaSessionInfo) {
        self.tab.store(tab, Ordering::Release);
        let _ = self.apply(info);
    }

    fn apply(&self, info: &MediaSessionInfo) -> windows::core::Result<()> {
        let s = &self.smtc;
        let has = |a: &str| info.actions.iter().any(|x| x == a);
        s.SetIsEnabled(true)?;
        // Play, pause and stop work without handlers (the page's media
        // elements); the others only with one.
        s.SetIsPlayEnabled(true)?;
        s.SetIsPauseEnabled(true)?;
        s.SetIsStopEnabled(true)?;
        s.SetIsNextEnabled(has("nexttrack"))?;
        s.SetIsPreviousEnabled(has("previoustrack"))?;
        s.SetIsFastForwardEnabled(has("seekforward"))?;
        s.SetIsRewindEnabled(has("seekbackward"))?;
        s.SetPlaybackStatus(match info.playback.as_str() {
            "playing" => MediaPlaybackStatus::Playing,
            "paused" => MediaPlaybackStatus::Paused,
            _ => MediaPlaybackStatus::Stopped,
        })?;
        let d = s.DisplayUpdater()?;
        d.ClearAll()?;
        d.SetType(MediaPlaybackType::Music)?;
        let m = d.MusicProperties()?;
        m.SetTitle(&HSTRING::from(info.title.as_deref().unwrap_or("")))?;
        m.SetArtist(&HSTRING::from(info.artist.as_str()))?;
        m.SetAlbumTitle(&HSTRING::from(info.album.as_str()))?;
        d.Update()?;
        let t = SystemMediaTransportControlsTimelineProperties::new()?;
        match info.position {
            Some((duration, rate, position)) if duration.is_finite() => {
                t.SetStartTime(span(0.0))?;
                t.SetEndTime(span(duration))?;
                t.SetPosition(span(position))?;
                t.SetMinSeekTime(span(0.0))?;
                t.SetMaxSeekTime(span(if has("seekto") { duration } else { 0.0 }))?;
                s.SetPlaybackRate(rate)?;
            }
            _ => {}
        }
        s.UpdateTimelineProperties(&t)?;
        Ok(())
    }

    pub(super) fn hide(&self) {
        self.tab.store(0, Ordering::Release);
        let _ = self.smtc.DisplayUpdater().and_then(|d| {
            d.ClearAll()?;
            d.Update()
        });
        let _ = self.smtc.SetPlaybackStatus(MediaPlaybackStatus::Closed);
        let _ = self.smtc.SetIsEnabled(false);
    }
}
