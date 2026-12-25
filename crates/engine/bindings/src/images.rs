//! Code images of the preludes: `build.rs` compiles every prelude when the
//! crate is built (`oxide_js_bytecode::image`), so a realm runs them without
//! parsing or compiling them. An image is used only for the exact source it
//! was made from (the engine checks the length and a hash of the text) and
//! is rebuilt whenever a prelude changes; anything else is compiled as
//! before.

use oxide_js::vm::eval::ScriptError;
use oxide_js::vm::{RealmId, Value, Vm};

include!(concat!(env!("OUT_DIR"), "/images.rs"));

/// The code image made for a prelude of `source`'s length, if any.
fn image(source: &str) -> Option<&'static [u8]> {
    IMAGES
        .iter()
        .find(|(len, _)| *len == source.len())
        .map(|(_, bytes)| *bytes)
}

/// Evaluates prelude `source` in `realm`, from its code image if it has one.
pub(crate) fn eval(vm: &mut Vm, source: &str, realm: RealmId) -> Result<Value, ScriptError> {
    match image(source) {
        Some(bytes) => vm.eval_script_image(source, bytes, realm),
        None => vm.eval_script_in(source, realm),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every prelude evaluated through [`eval`] has an image made from its
    /// current text, and the lengths that select them are unique.
    #[test]
    fn every_prelude_has_an_image() {
        let sources = [
            crate::view::PRELUDE,
            crate::dom::forms::FORMS_PRELUDE,
            crate::crypto::CRYPTO_PRELUDE,
            crate::fonts::FONTS_PRELUDE,
            crate::frames::FRAMES_PRELUDE,
            crate::editing::EDITING_PRELUDE,
            crate::compat::COMPAT_PRELUDE,
            crate::media::MEDIA_PRELUDE,
            crate::geometry::GEOMETRY_PRELUDE,
            crate::xpath::XPATH_PRELUDE,
            crate::aria::ARIA_PRELUDE,
            crate::workers::lazy::SVG_PRELUDE,
            crate::browser::BROWSER_PRELUDE,
            crate::cookies::COOKIES_PRELUDE,
            crate::streams::STREAMS_PRELUDE,
            crate::storage::STORAGE_PRELUDE,
            crate::workers::WORKERS_PRELUDE,
            crate::canvas::CANVAS_PRELUDE,
            crate::websocket::WEBSOCKET_PRELUDE,
            crate::webaudio::WEBAUDIO_PRELUDE,
            crate::webrtc::WEBRTC_PRELUDE,
            crate::webgl::WEBGL_PRELUDE,
            crate::scheduler::SCHEDULER_PRELUDE,
            crate::timeline::PERFORMANCE_PRELUDE,
            crate::locks::LOCKS_PRELUDE,
            crate::mediasession::MEDIASESSION_PRELUDE,
            crate::wakelock::WAKELOCK_PRELUDE,
            crate::gamepad::GAMEPAD_PRELUDE,
            crate::geolocation::GEOLOCATION_PRELUDE,
            crate::capture::CAPTURE_PRELUDE,
            crate::webcodecs::WEBCODECS_PRELUDE,
            crate::share::SHARE_PRELUDE,
            crate::animations::ANIMATIONS_PRELUDE,
            crate::typedom::TYPEDOM_PRELUDE,
            crate::speech::SPEECH_PRELUDE,
            crate::desktop::DESKTOP_PRELUDE,
            crate::observable::OBSERVABLE_PRELUDE,
        ];
        assert_eq!(IMAGES.len(), sources.len());
        let mut lens: Vec<usize> = IMAGES.iter().map(|(n, _)| *n).collect();
        lens.sort_unstable();
        lens.dedup();
        assert_eq!(lens.len(), IMAGES.len(), "two preludes of one length");
        for s in sources {
            let bytes = image(s).expect("an image");
            let code = oxide_js::raw::bytecode::image::decode_script(bytes, s).expect("decodes");
            assert_eq!(&*code.source, s);
        }
    }
}
