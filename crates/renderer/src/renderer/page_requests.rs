//! Page requests that need the browser (see `rustomium_bindings::browser`):
//! the file chooser of `<input type=file>`, permission prompts and the
//! permission store's decisions, fullscreen, printing, notifications, the
//! popup blocker's reports, the keyboard layout and battery status (the
//! OS's, which this process cannot read), files dropped on the page, and HTTP
//! authentication challenges of top-level navigations.
//!
//! The renderer forwards; the browser decides (it checks user activation,
//! the tab's committed origin and its own permission store) and reads the
//! files the user picked: this process never opens files itself.

use std::sync::Arc;

use rustomium_bindings::browser::{BatteryStatus, BrowserReply, BrowserRequest};
use rustomium_dom::forms::SelectedFile;
use rustomium_net::ResponseHead;

use super::Renderer;
use crate::protocol::{
    ChosenFile, FromRenderer, NavigationId, PageReply, PageRequest, PermissionEntry, ToRenderer,
};

fn selected(files: Vec<ChosenFile>) -> Vec<SelectedFile> {
    files
        .into_iter()
        .map(|f| SelectedFile {
            name: f.name,
            mime: f.mime,
            last_modified_ms: f.last_modified_ms,
            relative_path: f.relative_path,
            data: Arc::from(f.data),
        })
        .collect()
}

fn to_protocol(request: BrowserRequest) -> Option<PageRequest> {
    Some(match request {
        BrowserRequest::ChooseFiles {
            accept,
            multiple,
            directory,
        } => PageRequest::ChooseFiles {
            accept,
            multiple,
            directory,
        },
        BrowserRequest::Permission { name, origin } => PageRequest::Permission { name, origin },
        BrowserRequest::Fullscreen { enter } => PageRequest::Fullscreen { enter },
        BrowserRequest::PointerLock { lock, unadjusted } => {
            PageRequest::PointerLock { lock, unadjusted }
        }
        BrowserRequest::Print => PageRequest::Print,
        BrowserRequest::KeyboardLayout => PageRequest::KeyboardLayout,
        BrowserRequest::Battery => PageRequest::Battery,
        BrowserRequest::Notification {
            origin,
            title,
            body,
        } => PageRequest::Notification {
            origin,
            title,
            body,
        },
        BrowserRequest::Media { origin, request } => PageRequest::Media { origin, request },
        BrowserRequest::Devices { origin } => PageRequest::Devices { origin },
        BrowserRequest::StopCapture { source } => PageRequest::StopCapture { source },
        BrowserRequest::WakeLock { hold } => PageRequest::WakeLock { hold },
        BrowserRequest::Gamepads { watch } => PageRequest::Gamepads { watch },
        BrowserRequest::Geolocation {
            active,
            high_accuracy,
        } => PageRequest::Geolocation {
            active,
            high_accuracy,
        },
        BrowserRequest::PictureInPicture(v) => PageRequest::PictureInPicture(v),
        BrowserRequest::PictureInPictureState(v) => PageRequest::PictureInPictureState(v),
        BrowserRequest::Speech(s) => PageRequest::Speech(s),
        BrowserRequest::EyeDropper => PageRequest::EyeDropper,
        BrowserRequest::EyeDropperStop => PageRequest::EyeDropperStop,
        BrowserRequest::IdleWatch { id, after } => PageRequest::IdleWatch { id, after },
        BrowserRequest::IdleStop { id } => PageRequest::IdleStop { id },
        BrowserRequest::GamepadEffect(e) => PageRequest::GamepadEffect(e),
        BrowserRequest::Share { title, text, url } => PageRequest::Share { title, text, url },
        BrowserRequest::PickEntries(r) => PageRequest::PickEntries(r),
        BrowserRequest::FsWrite { origin, grant } => PageRequest::FsWrite { origin, grant },
        BrowserRequest::WebAuthn {
            op,
            origin,
            top_origin,
            cross_origin,
            options,
        } => PageRequest::WebAuthn {
            op,
            origin,
            top_origin,
            cross_origin,
            options,
        },
        BrowserRequest::WebAuthnCancel => PageRequest::WebAuthnCancel,
        // Sent as a credentials report instead.
        BrowserRequest::StorePassword { .. } => return None,
        BrowserRequest::MediaSession(m) => {
            PageRequest::MediaSession(crate::protocol::MediaSessionInfo {
                title: m.title,
                artist: m.artist,
                album: m.album,
                artwork: m
                    .artwork
                    .into_iter()
                    .map(|a| (a.src, a.sizes, a.mime))
                    .collect(),
                playback: m.playback,
                position: m
                    .position
                    .map(|p| (p.duration, p.playback_rate, p.position)),
                actions: m.actions,
            })
        }
    })
}

impl Renderer {
    /// Sends the page's queued browser requests and popup blocker reports.
    pub(super) fn send_page_requests(&mut self) {
        let Some(doc) = self.doc.as_ref() else { return };
        let (requests, popups) = {
            let mut out = doc.outbox.borrow_mut();
            (
                std::mem::take(&mut out.browser_requests),
                std::mem::take(&mut out.popups_blocked),
            )
        };
        if requests.is_empty() && popups.is_empty() {
            return;
        }
        let url = doc.url.href();
        for (id, request) in requests {
            if let BrowserRequest::StorePassword { username, password } = request {
                self.send(FromRenderer::CredentialsSubmitted {
                    url: url.clone(),
                    username,
                    password,
                    new_password: false,
                });
                continue;
            }
            if let BrowserRequest::PictureInPictureState(v) = &request {
                self.media_in_window(v.map(|v| v.player));
            }
            if let Some(request) = to_protocol(request) {
                self.send(FromRenderer::PageRequest {
                    id,
                    request,
                    url: url.clone(),
                });
            }
        }
        for url in popups {
            self.send(FromRenderer::PopupBlocked { url });
        }
    }

    /// Handles the browser's page request messages ([`ToRenderer::PageReply`],
    /// [`ToRenderer::Permissions`], [`ToRenderer::DropFiles`]); gives other
    /// messages back.
    pub(super) fn page_message(&mut self, msg: ToRenderer) -> Option<ToRenderer> {
        match msg {
            ToRenderer::PageReply { id, reply } => {
                let reply = match reply {
                    PageReply::Files(files) => BrowserReply::Files(selected(files)),
                    PageReply::Permission(s) => BrowserReply::Permission(s),
                    PageReply::Fullscreen(b) => BrowserReply::Fullscreen(b),
                    PageReply::PointerLock(b) => BrowserReply::PointerLock(b),
                    PageReply::Done => BrowserReply::Done,
                    PageReply::KeyboardLayout(keys) => BrowserReply::KeyboardLayout(keys),
                    PageReply::Battery(b) => BrowserReply::Battery(BatteryStatus {
                        charging: b.charging,
                        charging_time: b.charging_time,
                        discharging_time: b.discharging_time,
                        level_percent: b.level_percent,
                    }),
                    PageReply::Media(r) => BrowserReply::Media(r),
                    PageReply::Devices(d) => BrowserReply::Devices(d),
                    PageReply::CaptureEnded(s) => BrowserReply::CaptureEnded(s),
                    PageReply::DevicesChanged => BrowserReply::DevicesChanged,
                    PageReply::Shared(b) => BrowserReply::Shared(b),
                    PageReply::Gamepads(mut pads) => {
                        pads.retain(rustomium_bindings::gamepad::GamepadSnapshot::valid);
                        BrowserReply::Gamepads(pads)
                    }
                    PageReply::Geolocation(p) => BrowserReply::Geolocation(p),
                    PageReply::PictureInPicture(e) => BrowserReply::PictureInPicture(e),
                    PageReply::Speech(e) => BrowserReply::Speech(e),
                    PageReply::EyeDropper(c) => BrowserReply::EyeDropper(c),
                    PageReply::Idle { id, state } => BrowserReply::Idle { id, state },
                    PageReply::Entries(r) => BrowserReply::Entries(r),
                    PageReply::WebAuthn(r) => BrowserReply::WebAuthn(r),
                    PageReply::MediaSessionAction {
                        action,
                        seek_offset,
                        seek_time,
                    } => BrowserReply::MediaSessionAction(
                        rustomium_bindings::mediasession::MediaSessionAction {
                            action,
                            seek_offset,
                            seek_time,
                        },
                    ),
                };
                self.deliver_reply(id, reply);
            }
            ToRenderer::Permissions(list) => {
                crate::view::set_permissions(
                    list.into_iter()
                        .map(
                            |PermissionEntry {
                                 origin,
                                 name,
                                 state,
                             }| (origin, name, state),
                        )
                        .collect(),
                );
                if let Some(doc) = self.doc.as_mut() {
                    doc.with_page(|p| p.call_hook("permissionsChanged", &[]));
                    doc.after_script();
                }
                self.process_outbox();
            }
            ToRenderer::PrintBegin => self.print_begin(),
            ToRenderer::PrintLayout { job, settings } => self.print_layout(job, settings),
            ToRenderer::PrintEnd => self.print_end(),
            ToRenderer::DropFiles { x, y, files } => {
                if let Some(target) = self.element_at(x, y) {
                    self.deliver_reply(0, BrowserReply::DropFiles(target, selected(files)));
                }
            }
            other => return Some(other),
        }
        None
    }

    fn deliver_reply(&mut self, id: u64, reply: BrowserReply) {
        if let Some(doc) = self.doc.as_mut() {
            doc.with_page(|p| p.deliver_browser_reply(id, reply));
            doc.dirty = true;
            doc.after_script();
        }
        self.process_outbox();
    }

    /// A `401` response to top-level navigation `id`: report its
    /// `WWW-Authenticate` challenge so the browser can ask for credentials.
    pub(super) fn report_auth_challenge(&self, id: NavigationId, head: &ResponseHead) {
        if head.status != 401 {
            return;
        }
        let challenge: Vec<String> = head
            .headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("www-authenticate"))
            .map(|(_, v)| String::from_utf8_lossy(v).into_owned())
            .collect();
        if challenge.is_empty() {
            return;
        }
        let mut challenge = challenge.join(", ");
        if challenge.len() > 8192 {
            return;
        }
        challenge.retain(|c| c != '\r' && c != '\n');
        self.send(FromRenderer::AuthRequired {
            id,
            url: head.url().to_owned(),
            challenge,
        });
    }
}
