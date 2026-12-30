//! Speech synthesis for pages (`speechSynthesis`), with the voices of the
//! operating system: Windows' (Windows.Media.SpeechSynthesis, played by a
//! `MediaPlayer`). Elsewhere there is none, and pages do not see the API
//! ([`available`]).
//!
//! One utterance is heard at a time in the whole browser; those of other
//! pages wait for it. The work is done on a thread of its own.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustomium_bindings::speech::{
    SpeechError, SpeechEvent, SpeechRequest, Spoken, Utterance, Voice,
};

/// How often the thread looks where the speaker is.
const TICK: Duration = Duration::from_millis(30);

/// A page: its tab and renderer.
type Page = (u64, u64);
type Events = Arc<Mutex<Vec<(Page, SpeechEvent)>>>;

enum Command {
    Page(Page, SpeechRequest),
    /// The tab went to another page, or closed.
    Gone(u64),
}

struct Service {
    ask: Sender<Command>,
    events: Events,
}

static SERVICE: Mutex<Option<Service>> = Mutex::new(None);

/// Whether this system has speech.
pub(crate) fn available() -> bool {
    cfg!(windows)
}

/// What the document of `renderer` in `tab` wants.
pub(crate) fn request(
    tab: u64,
    renderer: u64,
    request: SpeechRequest,
    waker: &rustomium_renderer::Waker,
) {
    if !available() {
        return;
    }
    let mut service = SERVICE.lock().unwrap_or_else(PoisonError::into_inner);
    let s = service.get_or_insert_with(|| {
        let (ask, asked) = channel();
        let events = Events::default();
        let (out, waker) = (events.clone(), waker.clone());
        let spawned = std::thread::Builder::new()
            .name("rustomium-speech".into())
            .spawn(move || {
                let tell = |page, e| {
                    out.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push((page, e));
                    waker();
                };
                Speech::<os::Speaker, _>::new(tell).run(&asked);
            });
        if let Err(e) = spawned {
            eprintln!("rustomium: no speech: {e}");
        }
        Service { ask, events }
    });
    let _ = s.ask.send(Command::Page((tab, renderer), request));
}

/// The page of `tab` is gone: it falls silent.
pub(crate) fn gone(tab: u64) {
    let service = SERVICE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(s) = service.as_ref() {
        let _ = s.ask.send(Command::Gone(tab));
    }
}

/// What happened, for the renderers: (tab, renderer, event).
pub(crate) fn poll() -> Vec<(u64, u64, SpeechEvent)> {
    let service = SERVICE.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(s) = service.as_ref() else {
        return Vec::new();
    };
    let mut list = s.events.lock().unwrap_or_else(PoisonError::into_inner);
    list.drain(..).map(|((t, r), e)| (t, r, e)).collect()
}

/// Where a speaker is.
#[derive(Clone, Copy, Debug, PartialEq)]
// (Only Windows has a speaker that says something.)
#[cfg_attr(not(windows), allow(dead_code))]
enum Progress {
    /// It says something, at this time in it.
    At(Duration),
    Ended,
    Failed,
}

/// A word of an utterance: when it starts, where it is in the text and how
/// long it is (UTF-16 units).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Word {
    at: Duration,
    index: u32,
    length: u32,
}

/// What speaks.
trait Speak: Sized {
    fn voices() -> Vec<Voice>;
    /// Starts to say `u`; the words it will say.
    fn say(u: &Utterance) -> Result<(Self, Vec<Word>), SpeechError>;
    fn pause(&self, pause: bool);
    fn mute(&self, mute: bool);
    fn progress(&self) -> Progress;
}

struct Current<S> {
    page: Page,
    id: u64,
    speaker: S,
    words: VecDeque<Word>,
    at: Spoken,
    paused: bool,
    muted: bool,
}

/// The queue of the browser.
struct Speech<S, T: Fn(Page, SpeechEvent)> {
    tell: T,
    waiting: VecDeque<(Page, u64, Utterance)>,
    current: Option<Current<S>>,
}

impl<S: Speak, T: Fn(Page, SpeechEvent)> Speech<S, T> {
    fn new(tell: T) -> Self {
        Self {
            tell,
            waiting: VecDeque::new(),
            current: None,
        }
    }

    fn run(&mut self, asked: &Receiver<Command>) {
        loop {
            let command = if self.current.is_some() {
                asked.recv_timeout(TICK)
            } else {
                asked.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match command {
                Ok(c) => self.command(c),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.advance();
        }
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Gone(tab) => {
                self.waiting.retain(|((t, _), ..)| *t != tab);
                self.current.take_if(|c| c.page.0 == tab);
            }
            Command::Page(page, SpeechRequest::Voices) => {
                (self.tell)(page, SpeechEvent::Voices(S::voices()));
            }
            Command::Page(page, SpeechRequest::Speak(id, u)) => {
                self.waiting.push_back((page, id, u));
            }
            Command::Page(page, SpeechRequest::Cancel(id)) => {
                self.waiting.retain(|(p, i, _)| (*p, *i) != (page, id));
                self.current.take_if(|c| (c.page, c.id) == (page, id));
            }
            Command::Page(page, r) => {
                let (SpeechRequest::Pause(id) | SpeechRequest::Resume(id)) = r else {
                    return;
                };
                let pause = matches!(r, SpeechRequest::Pause(_));
                if let Some(c) = &mut self.current
                    && (c.page, c.id) == (page, id)
                    && c.paused != pause
                {
                    c.paused = pause;
                    c.speaker.pause(pause);
                    let event = if pause {
                        SpeechEvent::Paused(c.at)
                    } else {
                        SpeechEvent::Resumed(c.at)
                    };
                    (self.tell)(page, event);
                }
            }
        }
    }

    /// Tells how far the speaker is, and starts the next utterance.
    fn advance(&mut self) {
        if let Some(c) = &mut self.current {
            let mute = crate::media::tab_muted(c.page.0);
            if mute != std::mem::replace(&mut c.muted, mute) {
                c.speaker.mute(mute);
            }
            let progress = c.speaker.progress();
            if let Progress::At(t) = progress {
                c.at.elapsed = t.as_secs_f32();
                while let Some(w) = c.words.pop_front_if(|w| w.at <= t) {
                    c.at.index = w.index;
                    let at = Spoken {
                        elapsed: w.at.as_secs_f32(),
                        ..c.at
                    };
                    (self.tell)(c.page, SpeechEvent::Boundary(at, w.length));
                }
                return;
            }
            let event = if progress == Progress::Ended {
                SpeechEvent::Ended(c.at)
            } else {
                SpeechEvent::Failed(c.at, SpeechError::Failed)
            };
            (self.tell)(c.page, event);
            self.current = None;
        }
        while self.current.is_none()
            && let Some((page, id, u)) = self.waiting.pop_front()
        {
            let at = Spoken {
                id,
                elapsed: 0.0,
                index: 0,
            };
            match S::say(&u) {
                Ok((speaker, words)) => {
                    let muted = crate::media::tab_muted(page.0);
                    if muted {
                        speaker.mute(true);
                    }
                    (self.tell)(page, SpeechEvent::Started(at));
                    self.current = Some(Current {
                        page,
                        id,
                        speaker,
                        words: words.into(),
                        at,
                        paused: false,
                        muted,
                    });
                }
                Err(e) => (self.tell)(page, SpeechEvent::Failed(at, e)),
            }
        }
    }
}

/// The voice for `u` among `voices`: the one it names, else one of its
/// language (of its region, the system's choice first), else the system's.
#[cfg_attr(not(windows), allow(dead_code))]
fn choose(voices: &[Voice], u: &Utterance) -> Option<usize> {
    let lang = u.lang.replace('_', "-").to_ascii_lowercase();
    let base = lang.split('-').next().unwrap_or_default();
    let score = |v: &Voice| {
        let l = v.lang.to_ascii_lowercase();
        let named = !u.voice.is_empty() && v.uri == u.voice;
        let same = !lang.is_empty() && l == lang;
        let near = !base.is_empty() && l.split('-').next() == Some(base);
        (named, same, near, v.default)
    };
    // (The first of the best.)
    (0..voices.len()).rev().max_by_key(|&i| score(&voices[i]))
}

#[cfg(windows)]
mod os {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::Duration;

    use rustomium_bindings::speech::{SpeechError, Utterance, Voice};
    use windows::Foundation::TypedEventHandler;
    use windows::Media::Core::{MediaSource, SpeechCue};
    use windows::Media::Playback::MediaPlayer;
    use windows::Media::SpeechSynthesis::{
        SpeechSynthesisStream, SpeechSynthesizer, VoiceInformation,
    };
    use windows::core::{HSTRING, Interface, Result};

    use super::{Progress, Speak, Word};

    const ENDED: u8 = 1;
    const FAILED: u8 = 2;

    /// The player of one utterance.
    pub(super) struct Speaker {
        player: MediaPlayer,
        /// [`ENDED`] or [`FAILED`], from the player's thread.
        over: Arc<AtomicU8>,
    }

    impl Drop for Speaker {
        fn drop(&mut self) {
            let _ = self.player.Pause();
            let _ = self.player.Close();
        }
    }

    fn list() -> Result<Vec<(Voice, VoiceInformation)>> {
        let default = SpeechSynthesizer::DefaultVoice().and_then(|v| v.Id()).ok();
        let mut out = Vec::new();
        for v in SpeechSynthesizer::AllVoices()? {
            let name = format!("{} - {}", v.DisplayName()?, v.Language()?);
            let voice = Voice {
                uri: name.clone(),
                name,
                lang: v.Language()?.to_string(),
                default: v.Id().ok() == default,
            };
            out.push((voice, v));
        }
        Ok(out)
    }

    fn words(stream: &SpeechSynthesisStream) -> Result<Vec<Word>> {
        let mut out = Vec::new();
        for track in stream.TimedMetadataTracks()? {
            for cue in track.Cues()? {
                let cue: SpeechCue = cue.cast()?;
                let start = cue.StartPositionInInput()?.Value()?;
                let end = cue.EndPositionInInput()?.Value()?;
                out.push(Word {
                    at: Duration::from_nanos(cue.StartTime()?.Duration.max(0) as u64 * 100),
                    index: start.max(0) as u32,
                    // (The last unit is part of the word.)
                    length: (end - start + 1).max(0) as u32,
                });
            }
        }
        out.sort_by_key(|w| w.at);
        Ok(out)
    }

    fn start(u: &Utterance, voice: &VoiceInformation) -> Result<(Speaker, Vec<Word>)> {
        let synthesizer = SpeechSynthesizer::new()?;
        synthesizer.SetVoice(voice)?;
        let options = synthesizer.Options()?;
        options.SetIncludeWordBoundaryMetadata(true)?;
        options.SetAudioVolume(f64::from(u.volume))?;
        options.SetSpeakingRate(f64::from(u.rate).clamp(0.5, 6.0))?;
        options.SetAudioPitch(f64::from(u.pitch))?;
        let stream = synthesizer
            .SynthesizeTextToStreamAsync(&HSTRING::from(u.text.as_str()))?
            .join()?;
        let words = words(&stream).unwrap_or_default();
        let player = MediaPlayer::new()?;
        // (Not in the system's media controls.)
        player.CommandManager()?.SetIsEnabled(false)?;
        let over = Arc::new(AtomicU8::new(0));
        let ended = over.clone();
        player.MediaEnded(&TypedEventHandler::new(move |_, _| {
            ended.store(ENDED, Ordering::Release);
            Ok(())
        }))?;
        let failed = over.clone();
        player.MediaFailed(&TypedEventHandler::new(move |_, _| {
            failed.store(FAILED, Ordering::Release);
            Ok(())
        }))?;
        let source = MediaSource::CreateFromStream(&stream, &stream.ContentType()?)?;
        player.SetSource(&source)?;
        player.Play()?;
        Ok((Speaker { player, over }, words))
    }

    impl Speak for Speaker {
        fn voices() -> Vec<Voice> {
            let list = list().unwrap_or_default();
            list.into_iter().map(|(v, _)| v).collect()
        }

        fn say(u: &Utterance) -> std::result::Result<(Self, Vec<Word>), SpeechError> {
            let (voices, infos): (Vec<_>, Vec<_>) = list()
                .map_err(|_| SpeechError::Unavailable)?
                .into_iter()
                .unzip();
            let i = super::choose(&voices, u).ok_or(SpeechError::Unavailable)?;
            start(u, &infos[i]).map_err(|_| SpeechError::Failed)
        }

        fn pause(&self, pause: bool) {
            let _ = if pause {
                self.player.Pause()
            } else {
                self.player.Play()
            };
        }

        fn mute(&self, mute: bool) {
            let _ = self.player.SetIsMuted(mute);
        }

        fn progress(&self) -> Progress {
            match self.over.load(Ordering::Acquire) {
                ENDED => Progress::Ended,
                FAILED => Progress::Failed,
                _ => {
                    let at = self.player.PlaybackSession().and_then(|s| s.Position());
                    Progress::At(Duration::from_nanos(
                        at.map_or(0, |t| t.Duration.max(0) as u64 * 100),
                    ))
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod os {
    use rustomium_bindings::speech::{SpeechError, Utterance, Voice};

    use super::{Progress, Speak, Word};

    pub(super) struct Speaker;

    impl Speak for Speaker {
        fn voices() -> Vec<Voice> {
            Vec::new()
        }
        fn say(_: &Utterance) -> Result<(Self, Vec<Word>), SpeechError> {
            Err(SpeechError::Unavailable)
        }
        fn pause(&self, _: bool) {}
        fn mute(&self, _: bool) {}
        fn progress(&self) -> Progress {
            Progress::Ended
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    thread_local! {
        static NOW: Cell<Progress> = const { Cell::new(Progress::Ended) };
    }

    /// Says two words.
    struct Fake;

    impl Speak for Fake {
        fn voices() -> Vec<Voice> {
            Vec::new()
        }
        fn say(u: &Utterance) -> Result<(Self, Vec<Word>), SpeechError> {
            if u.text.is_empty() {
                return Err(SpeechError::Failed);
            }
            NOW.set(Progress::At(Duration::ZERO));
            let word = |ms, index| Word {
                at: Duration::from_millis(ms),
                index,
                length: 2,
            };
            Ok((Fake, vec![word(0, 0), word(500, 3)]))
        }
        fn pause(&self, _: bool) {}
        fn mute(&self, _: bool) {}
        fn progress(&self) -> Progress {
            NOW.get()
        }
    }

    fn utterance(text: &str) -> Utterance {
        Utterance {
            text: text.into(),
            lang: String::new(),
            voice: String::new(),
            volume: 1.0,
            rate: 1.0,
            pitch: 1.0,
        }
    }

    #[test]
    fn pages_speak_one_after_the_other() {
        let said = RefCell::new(Vec::new());
        let tell = |page: Page, e: SpeechEvent| {
            let e = match e {
                SpeechEvent::Started(s) => format!("start {}", s.id),
                SpeechEvent::Boundary(s, n) => format!("word {} {}+{n}", s.id, s.index),
                SpeechEvent::Paused(s) => format!("pause {}", s.index),
                SpeechEvent::Ended(s) => format!("end {}", s.id),
                SpeechEvent::Failed(s, _) => format!("fail {}", s.id),
                e => format!("{e:?}"),
            };
            said.borrow_mut().push((page.0, e));
        };
        let mut s = Speech::<Fake, _>::new(tell);
        let say = |id, text: &str| SpeechRequest::Speak(id, utterance(text));
        s.command(Command::Page((1, 1), say(1, "ab cd")));
        s.command(Command::Page((2, 2), say(1, "")));
        s.command(Command::Page((2, 2), say(2, "x")));
        s.command(Command::Page((3, 3), say(1, "y")));
        s.advance();
        s.advance();
        NOW.set(Progress::At(Duration::from_millis(600)));
        s.advance();
        s.command(Command::Page((1, 1), SpeechRequest::Pause(1)));
        s.command(Command::Page((2, 2), SpeechRequest::Pause(1)));
        NOW.set(Progress::Ended);
        s.advance();
        // The next page's fails; its other one is heard until it goes.
        s.command(Command::Gone(2));
        s.advance();
        let said = said.borrow();
        let said: Vec<_> = said.iter().map(|(t, e)| (*t, e.as_str())).collect();
        assert_eq!(
            said,
            [
                (1, "start 1"),
                (1, "word 1 0+2"),
                (1, "word 1 3+2"),
                (1, "pause 3"),
                (1, "end 1"),
                (2, "fail 1"),
                (2, "start 2"),
                (3, "start 1"),
            ]
        );
    }

    #[test]
    fn voices_follow_the_language() {
        let voice = |name: &str, lang: &str, default| Voice {
            uri: name.into(),
            name: name.into(),
            lang: lang.into(),
            default,
        };
        let list = [
            voice("a", "en-US", false),
            voice("b", "en-GB", false),
            voice("c", "it-IT", true),
            voice("d", "it-IT", false),
        ];
        let pick = |lang: &str, name: &str| {
            let u = Utterance {
                lang: lang.into(),
                voice: name.into(),
                ..utterance("x")
            };
            choose(&list, &u).map(|i| list[i].name.as_str())
        };
        assert_eq!(pick("", ""), Some("c"));
        assert_eq!(pick("en", ""), Some("a"));
        assert_eq!(pick("en_GB", ""), Some("b"));
        assert_eq!(pick("fr-FR", ""), Some("c"));
        assert_eq!(pick("en-GB", "d"), Some("d"));
        assert_eq!(choose(&[], &utterance("x")), None);
    }
}
