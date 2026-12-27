//! What a navigation is asked for with, besides its URL: who started it,
//! and for a form submission the body and the policy its redirects are
//! checked against. The browser keeps that with the navigation, whichever
//! process it is for, and says it to the renderer that loads the document.

use rustomium_net::{Initiator, SiteLock};
use rustomium_renderer::protocol::{NavigationId, PostBody, Submission, initiator_of, vouched};
use rustomium_renderer::{RendererHandle, ToRenderer};

/// See the [module](self).
#[derive(Debug, Clone, Default)]
pub(crate) struct Request {
    pub(super) by: Initiator,
    post: Option<PostBody>,
    guard: Option<Box<rustomium_csp::Guard>>,
    /// Redirects to other sites so far.
    hops: u8,
}

impl Request {
    /// A plain request, started `by`.
    pub(super) fn by(by: Initiator) -> Request {
        Request {
            by,
            ..Request::default()
        }
    }

    /// The request of a form, as the renderer with the site lock `lock`
    /// describes it: it speaks for its own site only. `user`: the user had
    /// a part in it, by the browser's own record.
    pub(super) fn of(form: Submission, lock: Option<&SiteLock>, user: bool) -> Request {
        let form = vouched(form, lock, user);
        Request {
            by: initiator_of(&form),
            post: form.post,
            guard: form.guard,
            hops: form.hops,
        }
    }

    /// The rest of it after a redirect to another site; `None`: there were
    /// too many.
    pub(super) fn redirected(&self, keeps_body: bool) -> Option<Request> {
        let hops = self.hops + 1;
        (hops <= rustomium_renderer::protocol::MAX_HOPS).then(|| Request {
            by: self.by.clone().redirected(),
            post: self.post.as_ref().filter(|_| keeps_body).cloned(),
            guard: self.guard.clone(),
            hops,
        })
    }

    /// The document is there: the body is not needed any more, and never
    /// sent again.
    pub(super) fn answered(&mut self) {
        self.post = None;
    }

    /// The same for the renderer that takes the frame's navigation to `url`
    /// over.
    pub(super) fn into_submission(self, url: &str) -> Box<Submission> {
        let by = self.by.towards(url);
        Box::new(Submission {
            post: self.post,
            origin: by.origin.unwrap_or_else(|| "null".into()),
            referrer: by.referrer,
            nameless: by.nameless,
            user: by.user,
            hops: self.hops,
            guard: self.guard,
        })
    }

    /// Tells `r` about the request for `url`, which is what it is asked to
    /// load next: with the message returned, if it is a `POST`.
    pub(super) fn announce(
        &self,
        r: &RendererHandle,
        id: NavigationId,
        url: &str,
    ) -> Option<ToRenderer> {
        r.send(ToRenderer::NavigationInitiator(
            self.by.clone().towards(url),
        ));
        if let Some(csp) = &self.guard {
            r.send(ToRenderer::NavigationGuard {
                url: url.to_owned(),
                csp: csp.clone(),
            });
        }
        self.post.as_ref().map(|post| ToRenderer::NavigatePost {
            id,
            url: url.to_owned(),
            body: post.body.clone(),
            content_type: post.content_type.clone(),
        })
    }
}
