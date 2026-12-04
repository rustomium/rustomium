//! Omnibox autocompletion: debounced queries, inline completion rules,
//! the dropdown's keyboard and pointer use, Escape, Shift+Delete.

use rustomium_gfx::Size;
use rustomium_text::FontContext;
use rustomium_ui::widgets::TextField;
use rustomium_ui::{
    BrowserShell, InputEvent, KeyEvent, Modifiers, NamedKey, OMNIBOX_DEBOUNCE, OmniboxQuery,
    OmniboxSuggestion, PointerButton, ShellCommand, ShellOptions, SuggestionKind, Theme,
};

struct Harness {
    s: BrowserShell,
    time: f64,
}

impl Harness {
    fn new() -> Self {
        let mut s = BrowserShell::new(ShellOptions {
            theme: Theme::light(),
            custom_frame: true,
            fonts: FontContext::bundled_only(),
        });
        s.set_size(Size::new(1000.0, 700.0));
        s.paint();
        s.focus_omnibox();
        let mut h = Harness { s, time: 1.0 };
        h.s.set_time(h.time);
        h
    }

    fn advance(&mut self, dt: f64) {
        self.time += dt;
        self.s.set_time(self.time);
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.s.handle_input(&InputEvent::Key(KeyEvent::character(
                &c.to_string(),
                Modifiers::default(),
            )));
        }
    }

    fn key(&mut self, k: NamedKey) {
        self.s
            .handle_input(&InputEvent::Key(KeyEvent::named(k, Modifiers::default())));
    }

    fn shift_key(&mut self, k: NamedKey) {
        self.s.handle_input(&InputEvent::Key(KeyEvent::named(
            k,
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        )));
    }

    /// Waits out the debounce and takes the query.
    fn query(&mut self) -> OmniboxQuery {
        assert!(self.s.next_frame().is_some(), "a query wakes the loop");
        self.advance(OMNIBOX_DEBOUNCE);
        self.s.take_omnibox_query().expect("a query")
    }

    /// Answers the pending query like the browser: with inline completion
    /// the completed page comes first.
    fn answer(&mut self, history: &[(&str, &str)]) -> OmniboxQuery {
        let q = self.query();
        let mut rows = Vec::new();
        let mut inline = None;
        let typed = OmniboxSuggestion {
            kind: SuggestionKind::Search,
            title: q.text.clone(),
            detail: "Search with DuckDuckGo".into(),
            url: format!("https://duckduckgo.com/?q={}", q.text),
            fill: q.text.clone(),
        };
        for (url, title) in history {
            let shown = url
                .trim_start_matches("https://")
                .trim_start_matches("www.")
                .trim_end_matches('/');
            if q.allow_inline
                && rows.is_empty()
                && inline.is_none()
                && shown.starts_with(&q.text)
                && shown.len() > q.text.len()
            {
                inline = Some(shown[q.text.len()..].to_owned());
            }
            rows.push(OmniboxSuggestion {
                kind: SuggestionKind::History,
                title: (*title).into(),
                detail: shown.into(),
                url: (*url).into(),
                fill: shown.into(),
            });
        }
        if inline.is_some() {
            rows.insert(1, typed);
        } else {
            rows.insert(0, typed);
        }
        self.s.set_omnibox_suggestions(q.id, rows, inline);
        self.s.paint();
        q
    }

    fn field(&mut self) -> (String, std::ops::Range<usize>) {
        let id = self.s.omnibox();
        let f = self.s.ui().widget::<TextField>(id).unwrap();
        (f.text().to_owned(), f.selection())
    }
}

const HISTORY: &[(&str, &str)] = &[
    ("https://www.example.com/", "Example Domain"),
    ("https://docs.example.org/guide", "Example guide"),
];

#[test]
fn queries_are_debounced_and_stale_answers_dropped() {
    let mut h = Harness::new();
    h.type_text("ex");
    // Not before the user pauses.
    assert_eq!(h.s.take_omnibox_query(), None);
    h.advance(OMNIBOX_DEBOUNCE / 2.0);
    assert_eq!(h.s.take_omnibox_query(), None);
    h.type_text("a");
    h.advance(OMNIBOX_DEBOUNCE / 2.0);
    assert_eq!(h.s.take_omnibox_query(), None, "typing restarts the wait");
    h.advance(OMNIBOX_DEBOUNCE);
    let q = h.s.take_omnibox_query().expect("query");
    assert_eq!(q.text, "exa");
    assert!(q.allow_inline);
    assert_eq!(h.s.take_omnibox_query(), None, "asked once");
    // The user typed on before the answer: it is dropped.
    h.type_text("m");
    h.s.set_omnibox_suggestions(q.id, vec![], Some("mple.com".into()));
    assert!(!h.s.omnibox_dropdown_open());
    assert_eq!(h.field().0, "exam");
    // An empty omnibox asks nothing and shows nothing.
    for _ in 0..4 {
        h.key(NamedKey::Backspace);
    }
    assert_eq!(h.field().0, "");
    h.advance(1.0);
    assert_eq!(h.s.take_omnibox_query(), None);
}

#[test]
fn inline_completion_rules() {
    let mut h = Harness::new();
    h.type_text("ex");
    h.answer(HISTORY);
    assert!(h.s.omnibox_dropdown_open());
    // Completed inline, the completion selected.
    assert_eq!(h.field(), ("example.com".into(), 2..11));
    assert_eq!(h.s.omnibox_selected(), Some(0));
    assert_eq!(h.s.omnibox_typed(), "ex");
    // Typing goes on over the completion and is completed again.
    h.type_text("a");
    assert_eq!(h.field().0, "exa");
    h.answer(HISTORY);
    assert_eq!(h.field(), ("example.com".into(), 3..11));
    // Backspace removes the completion, and no completion comes back
    // while deleting.
    h.key(NamedKey::Backspace);
    assert_eq!(h.field(), ("exa".into(), 3..3));
    let q = h.answer(HISTORY);
    assert!(!q.allow_inline);
    assert_eq!(h.field(), ("exa".into(), 3..3));
    assert_eq!(
        h.s.omnibox_suggestions()[0].kind,
        SuggestionKind::Search,
        "the typed text is the default row"
    );
    h.key(NamedKey::Backspace);
    let q = h.answer(HISTORY);
    assert!(!q.allow_inline);
    assert_eq!(h.field().0, "ex");
    // Delete removes it too.
    h.type_text("a");
    h.answer(HISTORY);
    assert_eq!(h.field().0, "example.com");
    h.key(NamedKey::Delete);
    assert_eq!(h.field().0, "exa");
    assert!(!h.query().allow_inline);
    // Typing in the middle is not completed.
    h.key(NamedKey::Home);
    h.type_text("t");
    assert!(!h.query().allow_inline);
}

#[test]
fn enter_goes_to_the_inline_completed_page() {
    let mut h = Harness::new();
    h.type_text("ex");
    h.answer(HISTORY);
    h.s.take_commands();
    h.key(NamedKey::Enter);
    assert_eq!(
        h.s.take_commands(),
        [ShellCommand::Navigate("https://www.example.com/".into())]
    );
    assert!(!h.s.omnibox_dropdown_open());
    assert_eq!(h.s.ui().focused(), None);
}

#[test]
fn enter_before_the_rows_arrive_goes_to_the_text() {
    let mut h = Harness::new();
    h.type_text("ex");
    h.answer(HISTORY);
    // Typing on: the old rows stay up until the new ones come, but Enter
    // takes the text as typed.
    h.type_text("q");
    assert!(h.s.omnibox_dropdown_open());
    h.s.take_commands();
    h.key(NamedKey::Enter);
    assert_eq!(h.s.take_commands(), [ShellCommand::Navigate("exq".into())]);
}

#[test]
fn arrow_keys_select_rows() {
    let mut h = Harness::new();
    h.type_text("ex");
    h.answer(HISTORY);
    // Rows: example.com (inline), search "ex", docs.example.org.
    assert_eq!(h.s.omnibox_suggestions().len(), 3);
    h.key(NamedKey::ArrowDown);
    assert_eq!(h.s.omnibox_selected(), Some(1));
    assert_eq!(h.field(), ("ex".into(), 2..2));
    h.key(NamedKey::ArrowDown);
    assert_eq!(h.s.omnibox_selected(), Some(2));
    assert_eq!(h.field().0, "docs.example.org/guide");
    h.key(NamedKey::ArrowDown);
    assert_eq!(h.s.omnibox_selected(), Some(2), "stays on the last row");
    h.key(NamedKey::ArrowUp);
    h.key(NamedKey::ArrowUp);
    assert_eq!(h.s.omnibox_selected(), Some(0));
    assert_eq!(h.field(), ("example.com".into(), 2..11), "inline again");
    // The selected row is the omnibox's active descendant.
    let tree = h.s.accessibility_tree();
    let omnibox = h.s.omnibox();
    let omnibox = h.s.ui().access_id(omnibox);
    let row = h.s.omnibox_rows()[0];
    let row = h.s.ui().access_id(row);
    let (_, node) = tree.nodes.iter().find(|(id, _)| *id == omnibox).unwrap();
    assert_eq!(node.active_descendant(), Some(row));
    assert_eq!(node.is_expanded(), Some(true));
    // Enter on a row goes there.
    h.key(NamedKey::ArrowDown);
    h.key(NamedKey::ArrowDown);
    h.s.take_commands();
    h.key(NamedKey::Enter);
    assert_eq!(
        h.s.take_commands(),
        [ShellCommand::Navigate(
            "https://docs.example.org/guide".into()
        )]
    );
    assert_eq!(h.s.tabs()[0].url, "https://docs.example.org/guide");
}

#[test]
fn escape_restores_the_typed_text_then_closes() {
    let mut h = Harness::new();
    h.type_text("ex");
    h.answer(HISTORY);
    h.key(NamedKey::ArrowDown);
    h.key(NamedKey::ArrowDown);
    assert_eq!(h.field().0, "docs.example.org/guide");
    h.key(NamedKey::Escape);
    assert_eq!(h.field(), ("ex".into(), 2..2));
    assert!(h.s.omnibox_dropdown_open());
    h.key(NamedKey::Escape);
    assert!(!h.s.omnibox_dropdown_open());
    assert_eq!(h.field().0, "ex");
    // Then the omnibox's own Escape: back to the page's address.
    h.key(NamedKey::Escape);
    assert_eq!(h.field().0, "rustomium://welcome");
    // The inline completion alone also counts as a change.
    h.type_text("ex");
    h.answer(HISTORY);
    h.key(NamedKey::Escape);
    assert_eq!(h.field().0, "ex");
    assert!(h.s.omnibox_dropdown_open());
}

#[test]
fn shift_delete_removes_history_rows() {
    let mut h = Harness::new();
    h.type_text("ex");
    h.answer(HISTORY);
    h.s.take_commands();
    // On the search row it does nothing to the history.
    h.key(NamedKey::ArrowDown);
    h.shift_key(NamedKey::Delete);
    assert!(
        !h.s.take_commands()
            .iter()
            .any(|c| matches!(c, ShellCommand::DeleteHistoryUrl(_)))
    );
    // Typing on gives a fresh dropdown; the last row is a history row.
    assert_eq!(h.field().0, "ex");
    h.type_text("a");
    h.answer(HISTORY);
    h.key(NamedKey::ArrowDown);
    h.key(NamedKey::ArrowDown);
    h.s.take_commands();
    h.shift_key(NamedKey::Delete);
    assert_eq!(
        h.s.take_commands(),
        [ShellCommand::DeleteHistoryUrl(
            "https://docs.example.org/guide".into()
        )]
    );
    assert_eq!(h.s.omnibox_suggestions().len(), 2);
    assert_eq!(h.s.omnibox_selected(), Some(1));
    // The inline-completed page: removing it removes the completion.
    h.key(NamedKey::ArrowUp);
    assert_eq!(h.field().0, "example.com");
    h.shift_key(NamedKey::Delete);
    assert_eq!(
        h.s.take_commands(),
        [ShellCommand::DeleteHistoryUrl(
            "https://www.example.com/".into()
        )]
    );
    assert_eq!(h.field(), ("exa".into(), 3..3));
    assert_eq!(h.s.omnibox_suggestions().len(), 1);
}

#[test]
fn pointer_hover_and_click() {
    let mut h = Harness::new();
    h.type_text("ex");
    h.answer(HISTORY);
    let row = h.s.omnibox_rows()[2];
    let c = h.s.ui().rect(row).center();
    h.s.handle_input(&InputEvent::PointerMove(c));
    assert_eq!(h.s.ui().hovered(), Some(row));
    h.s.take_commands();
    h.s.handle_input(&InputEvent::PointerDown {
        pos: c,
        button: PointerButton::Primary,
    });
    // The omnibox keeps the focus while the button is down.
    let omnibox = h.s.omnibox();
    assert_eq!(h.s.ui().focused(), Some(omnibox));
    h.s.handle_input(&InputEvent::PointerUp {
        pos: c,
        button: PointerButton::Primary,
    });
    assert_eq!(
        h.s.take_commands(),
        [ShellCommand::Navigate(
            "https://docs.example.org/guide".into()
        )]
    );
    assert!(!h.s.omnibox_dropdown_open());
}

#[test]
fn closes_when_the_omnibox_loses_focus() {
    let mut h = Harness::new();
    h.type_text("ex");
    h.answer(HISTORY);
    let page = h.s.content_rect().center();
    h.s.handle_input(&InputEvent::PointerDown {
        pos: page,
        button: PointerButton::Primary,
    });
    assert!(!h.s.omnibox_dropdown_open());
    // A pending query is dropped too.
    h.s.focus_omnibox();
    h.type_text("x");
    h.s.activate_tab(1);
    h.advance(1.0);
    assert_eq!(h.s.take_omnibox_query(), None);
}
