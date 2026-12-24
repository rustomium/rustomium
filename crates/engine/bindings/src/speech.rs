//! Speech synthesis (<https://webaudio.github.io/web-speech-api/#tts-section>):
//! the native half of `speech.js`. The browser speaks, with the voices of
//! the operating system ([`BrowserRequest::Speech`]), and tells the page how
//! it goes ([`SpeechEvent`]). Only where the embedder can speak
//! ([`allow`]).

use oxide_js::vm::{CallCtx, JsResult, RealmId, Value, Vm};
use serde::{Deserialize, Serialize};

use crate::browser::BrowserRequest;
use crate::state::env;

pub(crate) const SPEECH_PRELUDE: &str = include_str!("speech.js");

/// The globals it defines.
pub(crate) const GLOBALS: &[&str] = &[
    "speechSynthesis",
    "SpeechSynthesis",
    "SpeechSynthesisUtterance",
    "SpeechSynthesisVoice",
    "SpeechSynthesisEvent",
    "SpeechSynthesisErrorEvent",
];

/// The longest text of an utterance (UTF-16 units).
pub const MAX_TEXT: usize = 32_767;

/// A voice of the system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Voice {
    /// Names it in [`Utterance::voice`].
    pub uri: String,
    /// Its name.
    pub name: String,
    /// The language it speaks (BCP 47).
    pub lang: String,
    /// Whether it is the system's choice.
    pub default: bool,
}

/// Something to say.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Utterance {
    /// What to say.
    pub text: String,
    /// Its language (BCP 47; may be empty).
    pub lang: String,
    /// The [`Voice::uri`] to use (empty: one for the language).
    pub voice: String,
    /// 0 to 1.
    pub volume: f32,
    /// 0.1 to 10; 1 is the usual rate.
    pub rate: f32,
    /// 0 to 2; 1 is the usual pitch.
    pub pitch: f32,
}

/// What a page wants.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SpeechRequest {
    /// The voices ([`SpeechEvent::Voices`]).
    Voices,
    /// Say something, under a number of the page's choice.
    Speak(u64, Utterance),
    /// Stop utterance n (no event follows).
    Cancel(u64),
    /// Pause utterance n.
    Pause(u64),
    /// Go on with utterance n.
    Resume(u64),
}

impl SpeechRequest {
    /// Whether the values are ones a page may send.
    pub fn valid(&self) -> bool {
        let Self::Speak(_, u) = self else { return true };
        u.text.encode_utf16().count() <= MAX_TEXT
            && u.lang.len() <= 256
            && u.voice.len() <= 1024
            && (0.0..=1.0).contains(&u.volume)
            && (0.0..=10.0).contains(&u.rate)
            && (0.0..=2.0).contains(&u.pitch)
    }
}

/// Where an utterance is: its number, seconds since its start, and the
/// UTF-16 unit of its text.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Spoken {
    /// The number of the utterance.
    pub id: u64,
    /// Seconds.
    pub elapsed: f32,
    /// The UTF-16 unit it is at.
    pub index: u32,
}

/// What happens to a page's speech.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SpeechEvent {
    /// The voices of the system.
    Voices(Vec<Voice>),
    /// It is heard now.
    Started(Spoken),
    /// A word starts, of so many UTF-16 units.
    Boundary(Spoken, u32),
    /// It is silent.
    Paused(Spoken),
    /// It goes on.
    Resumed(Spoken),
    /// It is said.
    Ended(Spoken),
    /// It could not be said.
    Failed(Spoken, SpeechError),
}

/// Why something could not be said.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpeechError {
    /// There are no voices.
    Unavailable,
    /// The system could not speak it.
    Failed,
}

/// `N.speech(what, id, text, lang, voice, volume, rate, pitch)`.
fn n_speech(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let what = vm.to_string(&c.arg(0))?.to_rust_string();
    let mut own = 0;
    if what != "voices" {
        own = vm.to_number(&c.arg(1))? as u64;
    }
    let realm = vm.realm;
    // (The numbers of a page: those of its documents apart.)
    let id = (own << 16) | u64::from(realm_number(vm, realm));
    let request = match what.as_str() {
        "voices" => SpeechRequest::Voices,
        "speak" => {
            let mut text =
                |n: usize| -> JsResult<String> { Ok(vm.to_string(&c.arg(n))?.to_rust_string()) };
            let (words, lang, voice) = (text(2)?, text(3)?, text(4)?);
            SpeechRequest::Speak(
                id,
                Utterance {
                    text: words,
                    lang: lang.chars().take(64).collect(),
                    voice,
                    volume: vm.to_number(&c.arg(5))? as f32,
                    rate: vm.to_number(&c.arg(6))? as f32,
                    pitch: vm.to_number(&c.arg(7))? as f32,
                },
            )
        }
        "pause" => SpeechRequest::Pause(id),
        "resume" => SpeechRequest::Resume(id),
        _ => SpeechRequest::Cancel(id),
    };
    {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        match request {
            SpeechRequest::Speak(..) => st.speech.speaking.push((realm, id)),
            SpeechRequest::Cancel(_) => st.speech.speaking.retain(|(_, i)| *i != id),
            _ => {}
        }
    }
    crate::browser::notify_browser(vm, BrowserRequest::Speech(request));
    Ok(Value::Undefined)
}

/// The speech of a page's documents.
#[derive(Debug, Default)]
pub struct SpeechState {
    /// The embedder can speak.
    allowed: bool,
    /// The documents that use it.
    realms: Vec<RealmId>,
    /// What each has the browser say.
    speaking: Vec<(RealmId, u64)>,
}

impl SpeechState {
    /// Whether a document has something said now.
    pub(crate) fn busy(&self) -> bool {
        !self.speaking.is_empty()
    }
}

fn realm_number(vm: &Vm, realm: RealmId) -> u16 {
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    let realms = &mut st.speech.realms;
    let at = realms.iter().position(|r| *r == realm).unwrap_or_else(|| {
        realms.push(realm);
        realms.len() - 1
    });
    at as u16
}

/// Offers speech in the current realm, and those made from now on.
pub fn allow(vm: &mut Vm) {
    env(vm).state.borrow_mut().speech.allowed = true;
    offer(vm);
}

/// Offers it in a new window realm, if the embedder can speak.
pub(crate) fn offer(vm: &mut Vm) {
    if env(vm).state.borrow().speech.allowed {
        crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::Speech);
    }
}

/// A document went away: it falls silent.
pub(crate) fn discard_realm(vm: &Vm, realm: RealmId) {
    let gone: Vec<u64> = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        let speaking = &mut st.speech.speaking;
        let gone = speaking.iter().filter(|(r, _)| *r == realm);
        let gone = gone.map(|(_, id)| *id).collect();
        speaking.retain(|(r, _)| *r != realm);
        gone
    };
    for id in gone {
        crate::browser::notify_browser(vm, BrowserRequest::Speech(SpeechRequest::Cancel(id)));
    }
}

/// The browser says how it goes.
pub(crate) fn deliver(vm: &mut Vm, event: &SpeechEvent) {
    let (what, at, length) = match event {
        SpeechEvent::Voices(list) => {
            let list = Value::str(&serde_json::to_string(list).unwrap_or_else(|_| "[]".into()));
            let realms = env(vm).state.borrow().speech.realms.clone();
            for realm in realms {
                call(vm, realm, &[Value::str("voices"), list.clone()]);
            }
            return;
        }
        SpeechEvent::Started(at) => ("start", at, 0),
        SpeechEvent::Boundary(at, length) => ("boundary", at, *length),
        SpeechEvent::Paused(at) => ("pause", at, 0),
        SpeechEvent::Resumed(at) => ("resume", at, 0),
        SpeechEvent::Ended(at) => ("end", at, 0),
        SpeechEvent::Failed(at, SpeechError::Unavailable) => ("synthesis-unavailable", at, 0),
        SpeechEvent::Failed(at, SpeechError::Failed) => ("synthesis-failed", at, 0),
    };
    let realm = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        let speaking = &mut st.speech.speaking;
        let Some(i) = speaking.iter().position(|(_, id)| *id == at.id) else {
            return;
        };
        let realm = speaking[i].0;
        if matches!(event, SpeechEvent::Ended(_) | SpeechEvent::Failed(..)) {
            speaking.swap_remove(i);
        }
        realm
    };
    let args = [
        Value::str(what),
        Value::Number((at.id >> 16) as f64),
        Value::Number(f64::from(at.elapsed)),
        Value::Number(f64::from(at.index)),
        Value::Number(f64::from(length)),
    ];
    call(vm, realm, &args);
}

fn call(vm: &mut Vm, realm: RealmId, args: &[Value]) {
    let Some(f) = crate::frames::realm_hook(vm, realm, "speech") else {
        return;
    };
    let saved = std::mem::replace(&mut vm.realm, realm);
    if let Err(t) = vm.call(&f, Value::Undefined, args) {
        let _ = crate::dom::events::report_exception(vm, t);
    }
    vm.realm = saved;
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("speech", 8, n_speech),
    ("sticky", 0, crate::share::n_sticky),
    ("registerHook", 2, crate::frames::n_register_realm_hook),
];

/// Runs [`SPEECH_PRELUDE`] in the current realm.
pub(crate) fn install_speech_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:speech", SPEECH_PRELUDE, NATIVES);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utterances_are_checked() {
        let u = Utterance {
            text: "hello".into(),
            lang: "en".into(),
            voice: String::new(),
            volume: 1.0,
            rate: 1.0,
            pitch: 1.0,
        };
        assert!(SpeechRequest::Speak(1, u.clone()).valid());
        let long = Utterance {
            text: "a".repeat(MAX_TEXT + 1),
            ..u.clone()
        };
        let loud = Utterance {
            volume: f32::NAN,
            ..u
        };
        assert!(!SpeechRequest::Speak(1, long).valid());
        assert!(!SpeechRequest::Speak(1, loud).valid());
    }
}
