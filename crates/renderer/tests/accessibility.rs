//! The renderer's accessibility tree (`docs/design-accessibility.md`):
//! nothing is sent until enabled; then a full tree, incremental updates
//! after DOM changes, live-region announcements, and actions.

use std::time::{Duration, Instant};

use rustomium_accessibility::mirror::Mirror;
use rustomium_accessibility::protocol::{AxActionKind, AxLive, AxRequest, AxRole, AxTreeUpdate};
use rustomium_ipc::{ThreadLauncher, Transport, Validate};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, ToRenderer, Viewport,
    load_blocking, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

const PAGE: &str = "<!doctype html><title>Test</title><h1>Heading</h1>\
<label for=f>Name</label><input id=f value=abc>\
<button id=b onclick=\"document.getElementById('s').textContent='Saved '+(++window.n)\">Save</button>\
<div role=status id=s></div><script>window.n=0</script>";

fn renderer() -> RendererHandle {
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    spawn_renderer(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        net,
        RendererOptions {
            system_fonts: false,
            javascript: true,
            logging: false,
        },
        None,
    )
    .expect("renderer")
}

/// The next accessibility update within `wait`.
fn next_update(r: &RendererHandle, wait: Duration) -> Option<AxTreeUpdate> {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        match r.recv_timeout(left) {
            Ok(Some(FromRenderer::AxUpdate(u))) => {
                u.validate().expect("valid update");
                return Some(*u);
            }
            Ok(Some(FromRenderer::FrameReady { .. })) => {
                let _ = r.frames().take();
            }
            Ok(_) => {}
            Err(e) => panic!("renderer gone: {e:?}"),
        }
    }
}

fn find(m: &Mirror, role: AxRole, name: &str) -> Option<u64> {
    m.all().into_iter().find(|&id| {
        m.node(id)
            .is_some_and(|n| n.role == Some(role) && n.name.as_deref() == Some(name))
    })
}

#[test]
fn tree_is_sent_only_when_enabled_then_incrementally() {
    let r = renderer();
    let url = format!("data:text/html,{}", PAGE.replace('#', "%23"));
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(30));
    assert!(out.complete);
    // Not enabled: nothing.
    assert!(next_update(&r, Duration::from_millis(500)).is_none());
    assert!(r.send(ToRenderer::Accessibility(AxRequest::Enable(true))));
    let first = next_update(&r, Duration::from_secs(10)).expect("full tree");
    assert!(first.reset);
    let mut m = Mirror::new();
    m.apply(first).unwrap();
    let root = m.node(m.root()).unwrap();
    assert_eq!(root.role, Some(AxRole::RootWebArea));
    assert_eq!(root.name.as_deref(), Some("Test"));
    let h = find(&m, AxRole::Heading, "Heading").expect("heading");
    assert_eq!(m.node(h).unwrap().level, Some(1));
    assert!(m.node(h).unwrap().bounds.is_some_and(|b| b.width > 0.0));
    let field = find(&m, AxRole::TextBox, "Name").expect("labelled field");
    assert_eq!(m.node(field).unwrap().value.as_deref(), Some("abc"));
    let button = find(&m, AxRole::Button, "Save").expect("button");

    // Clicking through the accessibility action runs the page's handler:
    // the status text changes and is announced.
    assert!(r.send(ToRenderer::Accessibility(AxRequest::Action {
        node: button,
        action: AxActionKind::Click,
    })));
    let mut announced = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    while announced.is_none() && Instant::now() < deadline {
        let Some(u) = next_update(&r, Duration::from_secs(5)) else {
            break;
        };
        assert!(!u.reset, "incremental");
        assert!(u.nodes.len() < 10, "only changed nodes: {}", u.nodes.len());
        announced = u.announcements.first().cloned();
        m.apply(u).unwrap();
    }
    let a = announced.expect("live region announcement");
    assert_eq!(a.text, "Saved 1");
    assert_eq!(a.live, AxLive::Polite);

    // Setting the field's value.
    assert!(r.send(ToRenderer::Accessibility(AxRequest::Action {
        node: field,
        action: AxActionKind::SetValue("new value".into()),
    })));
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let Some(u) = next_update(&r, Duration::from_secs(5)) else {
            break;
        };
        m.apply(u).unwrap();
        if m.node(field).and_then(|n| n.value.as_deref()) == Some("new value") {
            break;
        }
    }
    assert_eq!(
        m.node(field).and_then(|n| n.value.as_deref()),
        Some("new value")
    );

    // Disabled again: no more updates.
    assert!(r.send(ToRenderer::Accessibility(AxRequest::Enable(false))));
    assert!(r.send(ToRenderer::Accessibility(AxRequest::Action {
        node: button,
        action: AxActionKind::Click,
    })));
    assert!(next_update(&r, Duration::from_millis(800)).is_none());
    r.shutdown();
}
