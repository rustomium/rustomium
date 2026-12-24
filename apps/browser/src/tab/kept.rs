//! Renderers of the sites a tab left, kept for Back and Forward: their
//! documents are frozen ([`ToRenderer::Park`]). When the tab returns to
//! such a site its renderer is used again, and shows the document of the
//! entry gone to if it still has it (it loads any other as usual).
//!
//! The frames in other processes of a kept page are frozen too
//! ([`ToRenderer::Freeze`]) and wait here, in a [`FrameSet`]; the page is
//! forgotten when one of them cannot be.
//!
//! Nothing a parked renderer says counts, except which documents it keeps; one that keeps none exits. There are few per tab, and all of them
//! together stay within a part of the machine's memory: those parked first
//! give way.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustomium_net::SiteLock;
use rustomium_renderer::protocol::{HistoryStep, SessionHistory};
use rustomium_renderer::{FromRenderer, RendererHandle, ToRenderer};

use super::frames::ChildFrame;
use super::{Tab, retire};

/// Most renderers parked per tab.
const MAX_PARKED: usize = 4;
/// How long a renderer may take to park its document.
const ANSWER: Duration = Duration::from_secs(5);
/// When a parked renderer goes though it still keeps documents (it drops
/// them itself after 10 minutes).
const MAX_AGE: Duration = Duration::from_secs(11 * 60);

pub(super) struct Parked {
    renderer: RendererHandle,
    since: Instant,
    /// It said what it keeps.
    answered: bool,
}

/// The frames of a kept page that are in other processes.
pub(super) struct FrameSet {
    /// The page's renderer, and its document's number in the history.
    renderer: u64,
    document: u64,
    frames: Vec<ChildFrame>,
    since: Instant,
    state: SetState,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum SetState {
    /// The page's renderer did not say yet that it keeps the page.
    Waiting,
    /// The frames were asked to stand still; so many answered.
    Asked(usize),
    /// All of them do; what they hold is known in [`ALL`] by this number.
    Frozen(u64),
    /// One cannot: the page is being forgotten. (Should it be shown before
    /// that, its frames load again.)
    Refused,
}

/// The parked renderers and frozen frame sets of all tabs, the first parked
/// first, with the memory they hold.
static ALL: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

fn all() -> std::sync::MutexGuard<'static, Vec<(u64, u64)>> {
    ALL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The memory all parked renderers may hold: 5 % of the machine's, 256 MB
/// at least and 2 GB at most.
fn budget() -> u64 {
    let part = rustomium_ipc::os::physical_memory().unwrap_or(0) / 20;
    part.clamp(256 << 20, 2 << 30)
}

/// Drops the first of `all` until the others fit in `budget`.
fn fit(all: &mut Vec<(u64, u64)>, budget: u64) {
    let mut total: u64 = all.iter().map(|p| p.1).sum();
    let gone = all
        .iter()
        .take_while(|p| {
            let over = total > budget;
            if over {
                total -= p.1;
            }
            over
        })
        .count();
    all.drain(..gone);
}

/// Whether documents at `lock` can be kept at all.
fn web(lock: Option<&SiteLock>) -> bool {
    lock.is_some_and(|l| {
        let l = l.to_string();
        l.starts_with("http://") || l.starts_with("https://")
    })
}

impl Tab {
    /// The tab goes from the site of `old`, its renderer so far, to another
    /// one: the renderer is parked if its documents may come back.
    pub(super) fn park(&mut self, old: RendererHandle, step: HistoryStep) {
        let comes_back = matches!(step, HistoryStep::Push | HistoryStep::Traverse(_));
        if !comes_back
            || self.frontend
            || !web(old.site_lock())
            || self.probe.unresponsive(Instant::now())
        {
            retire(old);
            return;
        }
        let history: SessionHistory = self.history.for_navigation(&self.url, step);
        old.send(ToRenderer::Park(history));
        self.set_frames_aside(old.id());
        self.parked.push(Parked {
            renderer: old,
            since: Instant::now(),
            answered: false,
        });
    }

    /// Ends the renderers parked first, above the limit (once the one the
    /// tab goes to is taken).
    pub(super) fn limit_parked(&mut self) {
        while self.parked.len() > MAX_PARKED {
            drop_parked(self.parked.remove(0));
        }
    }

    /// The parked renderer of the site `lock`, if there is one.
    pub(super) fn unpark(&mut self, lock: &SiteLock) -> Option<RendererHandle> {
        self.poll_parked();
        let at = (self.parked.iter()).position(|p| p.renderer.site_lock() == Some(lock))?;
        let p = self.parked.remove(at);
        all().retain(|k| k.0 != p.renderer.id());
        Some(p.renderer)
    }

    /// Hears the parked renderers; those that keep nothing, are gone, took
    /// too long or no longer fit exit.
    pub(super) fn poll_parked(&mut self) {
        if self.parked.is_empty() && self.frame_sets.is_empty() {
            return;
        }
        for mut p in std::mem::take(&mut self.parked) {
            let id = p.renderer.id();
            let mut keep = p.since.elapsed() < MAX_AGE;
            loop {
                match p.renderer.try_recv() {
                    Ok(Some(FromRenderer::Kept {
                        documents,
                        parked: true,
                    })) => {
                        keep &= !documents.is_empty();
                        kept_sets(&mut self.frame_sets, id, &documents);
                        if keep && !std::mem::replace(&mut p.answered, true) {
                            let usage = p.renderer.pid().and_then(rustomium_ipc::os::process_usage);
                            let mut all = all();
                            all.push((id, usage.map_or(0, |u| u.private_bytes)));
                            fit(&mut all, budget());
                        }
                    }
                    // (It is not shown: nothing else of it matters.)
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        keep = false;
                        break;
                    }
                }
            }
            keep &= if p.answered {
                all().iter().any(|k| k.0 == id)
            } else {
                p.since.elapsed() < ANSWER
            };
            if keep {
                self.parked.push(p);
            } else {
                drop_parked(p);
            }
        }
        self.poll_frame_sets();
    }

    /// Hears the frames that stand still.
    fn poll_frame_sets(&mut self) {
        for mut set in std::mem::take(&mut self.frame_sets) {
            let id = set.renderer;
            let main = (self.renderer.iter())
                .chain(self.parked.iter().map(|p| &p.renderer))
                .find(|r| r.id() == id);
            let Some(main) = main else {
                set.end();
                continue;
            };
            if !set.poll() {
                set.refuse(main);
            }
            self.frame_sets.push(set);
        }
    }

    /// The page shown goes and may be kept: its frames wait for that.
    /// `renderer`: the page's.
    pub(super) fn set_frames_aside(&mut self, renderer: u64) {
        let frames = self.take_frames();
        let Some(document) = self.history.current().map(|e| e.document) else {
            frames.into_iter().for_each(ChildFrame::end);
            return;
        };
        if !frames.is_empty() {
            self.frame_sets.push(FrameSet {
                renderer,
                document,
                frames,
                since: Instant::now(),
                state: SetState::Waiting,
            });
        }
    }

    /// The tab's renderer keeps `documents`.
    pub(super) fn renderer_keeps(&mut self, documents: &[u64]) {
        if let Some(r) = &self.renderer {
            kept_sets(&mut self.frame_sets, r.id(), documents);
        }
    }

    /// The kept page `document` is shown again: so are its frames.
    pub(super) fn bring_frames_back(&mut self, document: u64) {
        let Some(id) = self.renderer.as_ref().map(RendererHandle::id) else {
            return;
        };
        let set = |s: &FrameSet| s.renderer == id && s.document == document;
        let Some(at) = self.frame_sets.iter().position(set) else {
            return;
        };
        let set = self.frame_sets.remove(at);
        set.forget_memory();
        self.show_frames(set.frames, set.state == SetState::Refused);
    }

    /// Ends the frames kept first, to make room for another frame. Returns
    /// whether there were any.
    pub(super) fn drop_oldest_frames(&mut self) -> bool {
        let live = |s: &&mut FrameSet| s.state != SetState::Refused;
        let Some(set) = self.frame_sets.iter_mut().find(live) else {
            return false;
        };
        let main = (self.renderer.iter())
            .chain(self.parked.iter().map(|p| &p.renderer))
            .find(|r| r.id() == set.renderer);
        match main {
            Some(main) => set.refuse(main),
            None => set.stop(),
        }
        true
    }

    /// Ends all kept frames.
    pub(super) fn drop_all_frame_sets(&mut self) {
        self.frame_sets.drain(..).for_each(FrameSet::end);
    }

    /// The renderers of kept pages' frames (the task manager).
    pub(crate) fn kept_frame_renderers(&self) -> impl Iterator<Item = &RendererHandle> {
        (self.frame_sets.iter()).flat_map(|s| s.frames.iter().filter_map(|f| f.renderer.as_ref()))
    }

    /// When [`Tab::poll_parked`] must run next.
    pub(super) fn parked_deadline(&self) -> Option<Instant> {
        let due = |p: &Parked| p.since + if p.answered { MAX_AGE } else { ANSWER };
        let asked = |s: &&FrameSet| matches!(s.state, SetState::Asked(_));
        let sets = self.frame_sets.iter().filter(asked);
        let sets = sets.map(|s| s.since + ANSWER);
        self.parked.iter().map(due).chain(sets).min()
    }

    /// Ends the parked renderers of sites no history entry is of any more.
    pub(super) fn forget_parked_sites(&mut self) {
        if self.parked.is_empty() {
            return;
        }
        let entries = self.history.entries().iter();
        let sites: Vec<SiteLock> = entries.map(|e| SiteLock::for_url_str(&e.url)).collect();
        for p in std::mem::take(&mut self.parked) {
            if p.renderer.site_lock().is_some_and(|l| sites.contains(l)) {
                self.parked.push(p);
            } else {
                drop_parked(p);
            }
        }
    }

    /// Ends all parked renderers.
    pub(super) fn drop_all_parked(&mut self) {
        self.parked.drain(..).for_each(drop_parked);
    }

    /// The parked renderers (the task manager).
    pub(crate) fn parked_renderers(&self) -> impl Iterator<Item = &RendererHandle> {
        self.parked.iter().map(|p| &p.renderer)
    }
}

/// Renderer `renderer` keeps `documents`: the frames of those stand still,
/// those of its other documents go.
fn kept_sets(sets: &mut Vec<FrameSet>, renderer: u64, documents: &[u64]) {
    for mut set in std::mem::take(sets) {
        if set.renderer == renderer && !documents.contains(&set.document) {
            set.end();
            continue;
        }
        if set.renderer == renderer && set.state == SetState::Waiting {
            set.since = Instant::now();
            set.state = SetState::Asked(0);
            for r in set.frames.iter().filter_map(|f| f.renderer.as_ref()) {
                r.send(ToRenderer::Freeze);
            }
        }
        sets.push(set);
    }
}

impl FrameSet {
    /// Reads the frames' messages; whether they all can stand still, as far
    /// as is known.
    fn poll(&mut self) -> bool {
        if self.state == SetState::Refused {
            return true;
        }
        let mut answers = 0;
        for f in &self.frames {
            // (A frame that crashed before.)
            let Some(r) = &f.renderer else { return false };
            loop {
                match r.try_recv() {
                    Ok(Some(FromRenderer::Kept {
                        documents,
                        parked: true,
                    })) => {
                        if documents.is_empty() {
                            return false;
                        }
                        answers += 1;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => return false,
                }
            }
        }
        match &mut self.state {
            SetState::Asked(n) => {
                *n += answers;
                if *n >= self.frames.len() {
                    let renderers = self.frames.iter().filter_map(|f| f.renderer.as_ref());
                    let bytes = (renderers.clone())
                        .filter_map(|r| rustomium_ipc::os::process_usage(r.pid()?))
                        .map(|u| u.private_bytes)
                        .sum();
                    let key = renderers.map(RendererHandle::id).min().unwrap_or(0);
                    self.state = SetState::Frozen(key);
                    let mut all = all();
                    all.push((key, bytes));
                    fit(&mut all, budget());
                    return all.iter().any(|k| k.0 == key);
                }
                self.since.elapsed() < ANSWER
            }
            SetState::Frozen(key) => all().iter().any(|k| k.0 == *key),
            SetState::Waiting | SetState::Refused => true,
        }
    }

    /// The page cannot be kept: `main`, its renderer, forgets it.
    fn refuse(&mut self, main: &RendererHandle) {
        main.send(ToRenderer::ForgetKept(self.document));
        self.stop();
    }

    /// Ends the frames' renderers.
    fn stop(&mut self) {
        self.forget_memory();
        self.state = SetState::Refused;
        self.frames.iter_mut().for_each(ChildFrame::stop);
    }

    fn forget_memory(&self) {
        if let SetState::Frozen(key) = self.state {
            all().retain(|k| k.0 != key);
        }
    }

    fn end(mut self) {
        self.stop();
    }
}

fn drop_parked(p: Parked) {
    all().retain(|k| k.0 != p.renderer.id());
    retire(p.renderer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_parked_give_way() {
        let mut all = vec![(1, 100), (2, 50), (3, 70)];
        fit(&mut all, 220);
        assert_eq!(all.len(), 3);
        fit(&mut all, 219);
        assert_eq!(all, [(2, 50), (3, 70)]);
        fit(&mut all, 10);
        assert!(all.is_empty());
        assert!((256 << 20..=2 << 30).contains(&budget()));
    }

    #[test]
    fn only_web_sites_are_parked() {
        let lock = |u: &str| SiteLock::for_url_str(u);
        assert!(web(Some(&lock("https://a.example/x"))));
        assert!(web(Some(&lock("http://127.0.0.1:80/"))));
        assert!(!web(Some(&lock("rustomium://settings/"))));
        assert!(!web(Some(&lock("file:///c:/x.html"))));
        assert!(!web(None));
    }
}
