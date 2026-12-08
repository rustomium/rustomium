//! Installed fonts for renderer processes: the browser's font service.
//!
//! A sandboxed renderer cannot read the system font directories or call
//! the platform's font APIs (D-31). The browser runs the font service
//! ([`rustomium_text::LocalSystemFonts`]: enumeration, matching by
//! family/weight/style/stretch, fallback by script and language) and gives
//! each renderer process a link to it ([`RemoteResources::fonts`]). The
//! renderer's [`FontContext`](rustomium_text::FontContext) asks by
//! descriptor ([`FontRequest`], in batches: one round trip per new font
//! stack or fallback search, not per glyph run) through [`FontServiceClient`];
//! answers name font files by content key, and each file a renderer has not
//! received yet comes along once as a read-only mapping of the file
//! ([`rustomium_ipc::os::SharedFile`]: the renderer maps the browser's open
//! file, sharing its pages with the system cache; nothing is copied).
//!
//! Display lists then name those files by content key and the browser
//! decodes them with its own mapping ([`rustomium_text::shared_system_font`]).
//!
//! In-process renderers (`--single-process`, tests) use
//! [`LocalSystemFonts`] directly.
//!
//! [`RemoteResources::fonts`]: crate::remote::RemoteResources::fonts

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustomium_ipc::os::{FileView, SharedFile, TransferToken, Transferer};
use rustomium_ipc::{Endpoint, Receiver, Sender};
use rustomium_text::{
    Blob, FontAnswer, FontRequest, LocalSystemFonts, SystemFamily, SystemFontProvider,
    common_font_requests, shared_system_font,
};
use serde::{Deserialize, Serialize};

/// Requests in one message, at most.
pub const MAX_FONT_REQUESTS: usize = 512;
/// Longest family name or language tag accepted.
const MAX_NAME_LEN: usize = 256;
/// How long a renderer waits for the font service.
const ANSWER_WAIT: Duration = Duration::from_secs(10);

/// A renderer's message to the font service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToFontService {
    /// Answer `requests` with [`FromFontService::Answers`] under `id`.
    Ask {
        /// Echoed in the answer.
        id: u64,
        /// The questions.
        requests: Vec<FontRequest>,
    },
}

/// How a font file reaches the renderer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FontFileData {
    /// A read-only mapping of the installed file
    /// ([`FileView::claim`]).
    Mapped(TransferToken),
    /// The bytes (fonts the platform does not give as files).
    Inline(Vec<u8>),
}

/// A font file the renderer receives with an answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FontFileGrant {
    /// The content key answers name it by.
    pub file: u64,
    /// The data.
    pub data: FontFileData,
}

/// The font service's message to a renderer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FromFontService {
    /// The answers to [`ToFontService::Ask`] `id`, in order, and the files
    /// they name that this renderer has not received before.
    Answers {
        /// The request id.
        id: u64,
        /// One answer per request.
        answers: Vec<FontAnswer>,
        /// New files.
        files: Vec<FontFileGrant>,
    },
}

/// Whether the service answers `request` (others get an empty answer:
/// names and tags beyond any real font's, non-ASCII scripts).
fn acceptable(request: &FontRequest) -> bool {
    match request {
        FontRequest::Family {
            family: SystemFamily::Named(name),
            ..
        } => !name.is_empty() && name.len() <= MAX_NAME_LEN,
        FontRequest::Family { .. } | FontRequest::FamilyNames => true,
        FontRequest::Fallback {
            script, language, ..
        } => {
            script.iter().all(u8::is_ascii_alphanumeric)
                && language.as_ref().is_none_or(|l| {
                    l.len() <= MAX_NAME_LEN
                        && l.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                })
        }
    }
}

/// Font files shared with renderer processes, by content key (opened once
/// per browser; each renderer gets its own read-only handle).
static OPEN: Mutex<Option<HashMap<u64, SharedFile>>> = Mutex::new(None);

/// The installed font file with content key `file` (one the font service
/// of this browser named) for the child reached through `transferer`: a
/// read-only mapping of the browser's open file, or the bytes when the
/// platform gave no file. Renderers get them with font answers; the GPU
/// process with the display lists that name them.
pub fn grant_file(file: u64, transferer: &Transferer) -> Option<FontFileGrant> {
    grant(file, transferer)
}

/// The child's side of [`grant_file`]: the file's content key and data
/// (`None` if the mapping cannot be claimed).
pub fn claim_file(grant: FontFileGrant) -> Option<(u64, Blob<u8>)> {
    let blob = match grant.data {
        FontFileData::Mapped(token) => match FileView::claim(token) {
            Ok(view) => Blob::new(Arc::new(view)),
            Err(e) => {
                eprintln!("rustomium: font file not mapped: {e}");
                return None;
            }
        },
        FontFileData::Inline(bytes) => Blob::new(Arc::new(bytes)),
    };
    Some((grant.file, blob))
}

fn grant(file: u64, transferer: &Transferer) -> Option<FontFileGrant> {
    let shared = shared_system_font(file)?;
    let mapped = shared.path.as_ref().and_then(|path| {
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        let open = open.get_or_insert_with(HashMap::new);
        let f = match open.get(&file) {
            Some(f) => f.clone(),
            None => {
                let f = SharedFile::open(path).ok()?;
                // The file must still hold the data the key was made of.
                if f.len() != shared.blob.as_ref().len() {
                    return None;
                }
                open.insert(file, f.clone());
                f
            }
        };
        transferer.shared_file(&f).ok()
    });
    Some(FontFileGrant {
        file,
        data: match mapped {
            Some(token) => FontFileData::Mapped(token),
            None => FontFileData::Inline(shared.blob.as_ref().to_vec()),
        },
    })
}

/// Serves one renderer's font link until it closes (the browser side; runs
/// on a thread of its own).
pub(crate) fn serve(endpoint: Endpoint<FromFontService, ToFontService>, transferer: Transferer) {
    let Endpoint { sender, receiver } = endpoint;
    let fonts = LocalSystemFonts::get();
    let mut sent: HashSet<u64> = HashSet::new();
    let log = std::env::var_os("RUSTOMIUM_FONT_LOG").is_some_and(|v| !v.is_empty());
    while let Ok(ToFontService::Ask { id, requests }) = receiver.recv() {
        if requests.len() > MAX_FONT_REQUESTS {
            eprintln!("rustomium: font service: too many requests; link closed");
            return;
        }
        let start = Instant::now();
        let answers: Vec<FontAnswer> = requests
            .iter()
            .map(|r| {
                if acceptable(r) {
                    fonts.answer_one(r)
                } else {
                    FontAnswer::Faces(Vec::new())
                }
            })
            .collect();
        let mut files = Vec::new();
        for answer in &answers {
            if let FontAnswer::Faces(faces) = answer {
                for face in faces {
                    if sent.insert(face.file)
                        && let Some(g) = grant(face.file, &transferer)
                    {
                        files.push(g);
                    }
                }
            }
        }
        if log {
            eprintln!(
                "rustomium: font service: {} request(s), {} new file(s) in {} µs",
                requests.len(),
                files.len(),
                start.elapsed().as_micros()
            );
        }
        if sender
            .send(FromFontService::Answers { id, answers, files })
            .is_err()
        {
            return;
        }
    }
}

/// Starts the font service for a renderer process reached through
/// `transferer`; returns the token of the renderer's end of the link.
pub(crate) fn start_service(transferer: &Transferer) -> std::io::Result<TransferToken> {
    let (service_end, renderer_end) = if transferer.is_os() {
        rustomium_ipc::os::os_link()?
    } else {
        rustomium_ipc::os::local_link()
    };
    let endpoint = service_end.into_endpoint::<FromFontService, ToFontService>()?;
    let token = transferer.link(renderer_end)?;
    let transferer = transferer.clone();
    warm_up();
    std::thread::Builder::new()
        .name("rustomium-font-service".into())
        .spawn(move || serve(endpoint, transferer))?;
    Ok(token)
}

/// Computes the answers renderers ask first ([`common_font_requests`])
/// on a background thread, once per browser, so the first renderer's
/// first layout does not wait for the platform's font enumeration.
pub fn warm_up() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("rustomium-font-warm-up".into())
            .spawn(|| {
                let fonts = LocalSystemFonts::get();
                for r in common_font_requests() {
                    fonts.answer_one(&r);
                }
            });
    });
}

struct ClientState {
    sender: Sender<ToFontService>,
    receiver: Receiver<FromFontService>,
    next_id: u64,
    /// An [`ToFontService::Ask`] whose answer has not been read yet.
    pending: Option<(u64, Vec<FontRequest>)>,
    answers: HashMap<FontRequest, FontAnswer>,
    files: HashMap<u64, Blob<u8>>,
    broken: bool,
    /// Round trips and the time spent waiting (`RUSTOMIUM_FONT_LOG`).
    round_trips: u64,
    waited: Duration,
}

/// The renderer's end of the font link: a [`SystemFontProvider`] that asks
/// the browser.
pub struct FontServiceClient {
    state: Mutex<ClientState>,
    log: bool,
}

impl std::fmt::Debug for FontServiceClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FontServiceClient")
    }
}

impl FontServiceClient {
    /// Connects through the link transferred under `token` and asks the
    /// common requests ahead of time.
    pub fn connect(token: TransferToken) -> std::io::Result<Arc<FontServiceClient>> {
        let endpoint = rustomium_ipc::os::LinkEnd::claim(token)?
            .into_endpoint::<ToFontService, FromFontService>()?;
        let client = FontServiceClient {
            state: Mutex::new(ClientState {
                sender: endpoint.sender,
                receiver: endpoint.receiver,
                next_id: 1,
                pending: None,
                answers: HashMap::new(),
                files: HashMap::new(),
                broken: false,
                round_trips: 0,
                waited: Duration::ZERO,
            }),
            log: std::env::var_os("RUSTOMIUM_FONT_LOG").is_some_and(|v| !v.is_empty()),
        };
        {
            let mut s = client.lock();
            let requests = common_font_requests();
            let id = s.send(requests.clone());
            s.pending = id.map(|id| (id, requests));
        }
        Ok(Arc::new(client))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ClientState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ClientState {
    fn send(&mut self, requests: Vec<FontRequest>) -> Option<u64> {
        if self.broken {
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        if self
            .sender
            .send(ToFontService::Ask { id, requests })
            .is_err()
        {
            self.broken = true;
            return None;
        }
        Some(id)
    }

    /// Waits for the answer to `id` and stores it.
    fn wait(&mut self, id: u64, requests: Vec<FontRequest>) {
        let start = Instant::now();
        let deadline = start + ANSWER_WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                eprintln!("rustomium: the font service did not answer");
                self.broken = true;
                break;
            }
            match self.receiver.recv_timeout(left) {
                Ok(Some(FromFontService::Answers {
                    id: got,
                    answers,
                    files,
                })) => {
                    self.take_files(files);
                    if got == id {
                        for (r, a) in requests.into_iter().zip(answers) {
                            self.answers.insert(r, a);
                        }
                        break;
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    self.broken = true;
                    break;
                }
            }
        }
        self.round_trips += 1;
        self.waited += start.elapsed();
    }

    fn take_files(&mut self, files: Vec<FontFileGrant>) {
        for (file, blob) in files.into_iter().filter_map(claim_file) {
            self.files.insert(file, blob);
        }
    }

    fn finish_pending(&mut self) {
        if let Some((id, requests)) = self.pending.take() {
            self.wait(id, requests);
        }
    }
}

impl SystemFontProvider for FontServiceClient {
    fn answer(&self, requests: &[FontRequest]) -> Vec<FontAnswer> {
        let mut s = self.lock();
        s.finish_pending();
        let mut missing: Vec<FontRequest> = Vec::new();
        for r in requests {
            if !s.answers.contains_key(r) && !missing.contains(r) {
                missing.push(r.clone());
            }
        }
        for chunk in missing.chunks(MAX_FONT_REQUESTS) {
            let start = Instant::now();
            if let Some(id) = s.send(chunk.to_vec()) {
                s.wait(id, chunk.to_vec());
            }
            if self.log {
                eprintln!(
                    "rustomium: fonts: asked {} ({:?}) in {} µs ({} round trips, {} ms waited so far)",
                    chunk.len(),
                    chunk.first(),
                    start.elapsed().as_micros(),
                    s.round_trips,
                    s.waited.as_millis()
                );
            }
        }
        requests
            .iter()
            .map(|r| {
                s.answers
                    .get(r)
                    .cloned()
                    .unwrap_or(FontAnswer::Faces(Vec::new()))
            })
            .collect()
    }

    fn file(&self, file: u64) -> Option<Blob<u8>> {
        let mut s = self.lock();
        if !s.files.contains_key(&file) {
            // Its grant may still be in the ahead-of-time answer.
            s.finish_pending();
        }
        s.files.get(&file).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustomium_text::{FaceAttributes, GenericSystemFamily};

    #[test]
    fn unreasonable_requests_are_not_served() {
        let attributes = FaceAttributes::default();
        assert!(acceptable(&FontRequest::Family {
            family: SystemFamily::Named("Arial".into()),
            attributes,
        }));
        assert!(!acceptable(&FontRequest::Family {
            family: SystemFamily::Named("x".repeat(300)),
            attributes,
        }));
        assert!(!acceptable(&FontRequest::Fallback {
            script: *b"A\0bc",
            language: None,
            attributes,
        }));
        assert!(!acceptable(&FontRequest::Fallback {
            script: *b"Latn",
            language: Some("en US".into()),
            attributes,
        }));
        assert!(acceptable(&FontRequest::Fallback {
            script: *b"Hani",
            language: Some("zh-Hant".into()),
            attributes,
        }));
    }

    /// A renderer's client against the service over an in-process link:
    /// answers match the local service and files arrive once.
    #[test]
    fn client_answers_like_the_local_service() {
        let token = start_service(&Transferer::local()).unwrap();
        let client = FontServiceClient::connect(token).unwrap();
        let request = FontRequest::Family {
            family: SystemFamily::Generic(GenericSystemFamily::SansSerif),
            attributes: FaceAttributes::default(),
        };
        let remote = client.answer(std::slice::from_ref(&request));
        let local = LocalSystemFonts::get().answer_one(&request);
        assert_eq!(remote, vec![local.clone()]);
        let faces = local.into_faces();
        let Some(face) = faces.first() else {
            eprintln!("no installed sans-serif font: skipped");
            return;
        };
        let blob = client
            .file(face.file)
            .expect("the file came with the answer");
        assert_eq!(
            rustomium_text::content_key(blob.as_ref()),
            face.file,
            "the mapped data is the file the key names"
        );
        // A system-font context over the client shapes with the same face.
        let mut cx = rustomium_text::FontContext::with_provider(client.clone());
        let fonts = cx.resolve(&rustomium_text::TextStyle::default());
        assert_eq!(fonts[0].system_file(), Some(face.file));
        assert_eq!(fonts[0].family_name(), face.family);
    }
}
