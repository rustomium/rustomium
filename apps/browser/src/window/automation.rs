//! Test automation over standard input (`cargo xtask browse`).
//!
//! Off unless the environment variable `RUSTOMIUM_AUTOMATION` is `stdin`.
//! Then a thread reads one command per line from standard input (only the
//! process that started the browser holds that pipe: nothing listens on a
//! socket) and the event loop runs them as if they were user input: clicks,
//! keys and typing become the same [`InputEvent`]s the `winit` translation
//! produces, so they go through the shell's hit-testing and shortcuts. Every
//! command is answered with one line on standard output:
//! `rustomium-automation: <n> ok|error <message>|<json>`, where `<n>` counts
//! commands from 1. Commands (coordinates are logical pixels of the window):
//!
//! - `state`: windows, tabs (title, URL, loading, renderer pid, crashes,
//!   rectangle, hovered link, audio indicator and its speaker button),
//!   whether each window is private,
//!   frames presented, scale, sizes, the audio service's counters, the GPU
//!   process (pid, restarts, path; frames it presented per window) (JSON)
//! - `move <x> <y>`, `click <x> <y> [mods]` (`mods` e.g. `ctrl`,
//!   `ctrl+shift`: held during the click), `rclick <x> <y>` (right button),
//!   `wheel <x> <y> <dy>`
//! - `key <spec>`: e.g. `ctrl+t`, `ctrl+shift+tab`, `alt+arrowleft`, `enter`
//! - `type <text>`: one key press per character
//! - `prompt`: the page request prompt shown in the first window (title,
//!   lines, fields, buttons; JSON, `null` when none)
//! - `answer <n>|close`: presses button `n` of that prompt (or closes it)
//! - `field <n> <text>`: sets the text of its field `n`
//! - `tasks`: the task manager's rows and per-process peaks (JSON; see
//!   `rustomium_features::tasks::json`)
//! - `trace start`: start a performance trace in every process;
//!   `trace stop <file>`: stop it and write it to `<file>` (Chrome Trace
//!   Event JSON; replies `{"file":…,"events":n}`). See `crate::tracing`.
//! - `open <url or text>`: navigates the active tab (as typing it in the
//!   address bar would)
//! - `stop-load`: the toolbar's Stop for the active tab
//! - `window <n>`: later input goes to window `n` (0: the first; windows
//!   are numbered as `state` lists them, developer tools windows too)
//! - `quit`: close the browser (as closing its windows would)
//!
//! End of input also closes the browser, so a harness that dies does not
//! leave it running.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex, PoisonError};

use rustomium_renderer::Waker;
use rustomium_ui::{InputEvent, KeyEvent, Modifiers, NamedKey, PointerButton};
use winit::event_loop::ActiveEventLoop;

use super::App;

/// The environment variable that turns automation on (value `stdin`).
const ENV: &str = "RUSTOMIUM_AUTOMATION";
/// Prefix of every reply line.
const REPLY: &str = "rustomium-automation:";

/// A parsed command.
#[derive(Debug, Clone, PartialEq)]
enum Command {
    State,
    Move(f32, f32),
    /// A primary click with the modifiers held.
    Click(f32, f32, Modifiers),
    RightClick(f32, f32),
    Wheel(f32, f32, f32),
    Key(KeyEvent),
    Type(String),
    Prompt,
    Answer(Option<usize>),
    Field(usize, String),
    Tasks,
    /// `trace start` (`None`) or `trace stop <file>`.
    Trace(Option<String>),
    Open(String),
    StopLoad,
    /// `window <n>`: the window that gets input.
    Window(usize),
    Quit,
}

/// The command channel and what it observed (hovered links, crashes).
#[derive(Debug, Default)]
pub(super) struct Automation {
    queue: Arc<Mutex<VecDeque<Option<String>>>>,
    count: u64,
    hover: HashMap<u64, String>,
    /// The window input goes to (`window <n>`).
    window: usize,
    crashes: HashMap<u64, u32>,
}

impl Automation {
    /// Starts reading standard input if `RUSTOMIUM_AUTOMATION=stdin`.
    pub(super) fn from_env(waker: Waker) -> Option<Self> {
        if std::env::var(ENV).ok()? != "stdin" {
            return None;
        }
        let automation = Self::default();
        let queue = automation.queue.clone();
        let spawned = std::thread::Builder::new()
            .name("automation".into())
            .spawn(move || {
                let stdin = std::io::stdin();
                for line in stdin.lock().lines() {
                    let Ok(line) = line else { break };
                    queue
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push_back(Some(line));
                    waker();
                }
                // End of input: close the browser.
                queue
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push_back(None);
                waker();
            });
        if let Err(e) = spawned {
            eprintln!("rustomium: cannot start automation: {e}");
            return None;
        }
        eprintln!("rustomium: automation enabled on standard input");
        Some(automation)
    }

    /// Records the link under the pointer of tab `id`.
    pub(super) fn hovered(&mut self, id: u64, link: Option<&str>) {
        match link {
            Some(l) => self.hover.insert(id, l.to_owned()),
            None => self.hover.remove(&id),
        };
    }

    /// Records that tab `id`'s renderer crashed or was terminated.
    pub(super) fn crashed(&mut self, id: u64) {
        *self.crashes.entry(id).or_default() += 1;
    }

    fn take(&mut self) -> Vec<Option<String>> {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }

    fn reply(&mut self, text: &str) {
        self.count += 1;
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{REPLY} {} {text}", self.count);
        let _ = out.flush();
    }
}

impl App {
    /// Runs the queued automation commands.
    pub(super) fn run_automation(&mut self, event_loop: &ActiveEventLoop) {
        let Some(lines) = self.automation.as_mut().map(Automation::take) else {
            return;
        };
        for line in lines {
            let Some(line) = line else {
                event_loop.exit();
                return;
            };
            let reply = match parse(&line) {
                Ok(command) => self.automation_command(event_loop, command),
                Err(e) => format!("error {e}"),
            };
            if let Some(a) = self.automation.as_mut() {
                a.reply(&reply);
            }
        }
    }

    fn automation_command(&mut self, event_loop: &ActiveEventLoop, command: Command) -> String {
        // Input goes to the first window (where new tabs open), or the
        // one `window <n>` chose.
        self.current = self.automation.as_ref().map_or(0, |a| a.window);
        if let Command::Window(n) = command {
            if n >= self.windows.len() {
                return format!("error no window {n}");
            }
            if let Some(a) = self.automation.as_mut() {
                a.window = n;
            }
            return "ok".into();
        }
        if self.current >= self.windows.len() {
            self.current = 0;
        }
        if self.windows.is_empty()
            && !matches!(
                command,
                Command::State | Command::Quit | Command::Tasks | Command::Trace(_)
            )
        {
            return "error no window".into();
        }
        let primary = PointerButton::Primary;
        match command {
            Command::State => return self.automation_state(),
            Command::Tasks => return self.automation_tasks(),
            Command::Move(x, y) => {
                self.input(event_loop, InputEvent::PointerMove(pt(x, y)));
            }
            Command::Click(x, y, _) | Command::RightClick(x, y) => {
                let pos = pt(x, y);
                let (button, mods) = match command {
                    Command::Click(_, _, mods) => (primary, mods),
                    _ => (PointerButton::Secondary, Modifiers::default()),
                };
                if mods != Modifiers::default() {
                    self.input(event_loop, InputEvent::Modifiers(mods));
                }
                self.input(event_loop, InputEvent::PointerMove(pos));
                self.input(event_loop, InputEvent::PointerDown { pos, button });
                self.input(event_loop, InputEvent::PointerUp { pos, button });
                if mods != Modifiers::default() {
                    self.input(event_loop, InputEvent::Modifiers(Modifiers::default()));
                }
            }
            Command::Wheel(x, y, dy) => {
                let pos = pt(x, y);
                self.input(event_loop, InputEvent::PointerMove(pos));
                self.input(
                    event_loop,
                    InputEvent::Wheel {
                        pos,
                        delta: rustomium_gfx::Vec2::new(0.0, dy),
                        precise: true,
                    },
                );
            }
            Command::Key(key) => {
                let mods = key.mods;
                self.input(event_loop, InputEvent::Modifiers(mods));
                self.input(event_loop, InputEvent::Key(key.clone()));
                self.input(event_loop, InputEvent::KeyUp(key));
                self.input(event_loop, InputEvent::Modifiers(Modifiers::default()));
            }
            Command::Type(text) => {
                for c in text.chars() {
                    let key = KeyEvent::character(&c.to_string(), Modifiers::default());
                    self.input(event_loop, InputEvent::Key(key.clone()));
                    self.input(event_loop, InputEvent::KeyUp(key));
                }
            }
            Command::Prompt => {
                let Some(state) = self.windows.first() else {
                    return "null".into();
                };
                return match state.shell.page_prompt() {
                    None => "null".into(),
                    Some(p) => {
                        let list = |v: Vec<String>| {
                            v.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(",")
                        };
                        format!(
                            "{{\"tab\":{},\"title\":{},\"lines\":[{}],\"fields\":[{}],\"buttons\":[{}]}}",
                            p.tab,
                            json_str(&p.title),
                            list(p.lines.clone()),
                            list(p.fields.iter().map(|f| f.label.clone()).collect()),
                            list(p.buttons.iter().map(|b| b.label.clone()).collect()),
                        )
                    }
                };
            }
            Command::Answer(button) => {
                let answered = self
                    .windows
                    .first_mut()
                    .is_some_and(|s| s.shell.answer_page_prompt(button));
                if !answered {
                    return "error no prompt".into();
                }
                let commands = self
                    .windows
                    .first_mut()
                    .map(|s| s.shell.take_commands())
                    .unwrap_or_default();
                for c in commands {
                    self.execute(event_loop, c);
                }
            }
            Command::Field(index, text) => {
                if let Some(s) = self.windows.first_mut() {
                    s.shell.set_page_prompt_field(index, &text);
                }
            }
            Command::Trace(None) => crate::tracing::start(),
            Command::Trace(Some(file)) => {
                return match crate::tracing::stop_and_save(Some(std::path::Path::new(&file))) {
                    Ok((file, events)) => format!(
                        "{{\"file\":{},\"events\":{events}}}",
                        json_str(&file.display().to_string())
                    ),
                    Err(e) => format!("error {e}"),
                };
            }
            Command::Open(text) => {
                // Through the shell, as the omnibox would: it gives up the
                // focus (a window opened without a URL focuses it), so
                // later scrolling keys reach the page.
                let commands = self
                    .windows
                    .get_mut(self.current)
                    .map(|s| {
                        s.shell.open_in_active_tab(&text);
                        s.shell.take_commands()
                    })
                    .unwrap_or_default();
                for c in commands {
                    self.execute(event_loop, c);
                }
            }
            Command::StopLoad => {
                self.execute(event_loop, rustomium_ui::ShellCommand::Stop);
            }
            // Handled above.
            Command::Window(_) => {}
            Command::Quit => {
                event_loop.exit();
            }
        }
        "ok".into()
    }

    /// The `state` reply (JSON).
    fn automation_state(&mut self) -> String {
        let (hover, crashes) = match &self.automation {
            Some(a) => (a.hover.clone(), a.crashes.clone()),
            None => Default::default(),
        };
        let mut windows = Vec::new();
        for state in &mut self.windows {
            let scale = state.window.scale_factor();
            let inner = state.window.inner_size();
            let pos = |p: Result<winit::dpi::PhysicalPosition<i32>, _>| {
                p.map_or("null".to_owned(), |p| format!("[{},{}]", p.x, p.y))
            };
            let inner_pos = pos(state.window.inner_position());
            let outer_pos = pos(state.window.outer_position());
            let content = rect_json(state.shell.content_rect());
            let active = state.shell.active_tab();
            let infos: Vec<(u64, String, String, bool)> = state
                .shell
                .tabs()
                .iter()
                .map(|t| (t.id, t.title.clone(), t.url.clone(), t.loading))
                .collect();
            let mut tabs = Vec::new();
            for (index, (id, title, url, loading)) in infos.into_iter().enumerate() {
                let rect = state
                    .shell
                    .tab_rect(index)
                    .map_or("null".to_owned(), rect_json);
                let tab = state.tabs.iter().find(|t| t.id == id);
                let pid = tab
                    .and_then(crate::tab::Tab::renderer_pid)
                    .map_or("null".to_owned(), |p| p.to_string());
                let history = tab.map_or((false, false), |t| {
                    (t.history.can_go_back(), t.history.can_go_forward())
                });
                let audio = match state.shell.tab_audio(id) {
                    rustomium_ui::TabAudio::None => "none",
                    rustomium_ui::TabAudio::Audible => "audible",
                    rustomium_ui::TabAudio::Muted => "muted",
                };
                let speaker = state
                    .shell
                    .tab_audio_rect(index)
                    .map_or("null".to_owned(), rect_json);
                tabs.push(format!(
                    "{{\"id\":{id},\"title\":{},\"url\":{},\"loading\":{loading},\
                     \"renderer_pid\":{pid},\"crashes\":{},\"can_go_back\":{},\
                     \"can_go_forward\":{},\"rect\":{rect},\"hover\":{},                     \"audio\":\"{audio}\",\"speaker\":{speaker}}}",
                    json_str(&title),
                    json_str(&url),
                    crashes.get(&id).copied().unwrap_or(0),
                    history.0,
                    history.1,
                    hover.get(&id).map_or("null".to_owned(), |h| json_str(h)),
                ));
            }
            windows.push(format!(
                "{{\"frames\":{},\"scale\":{scale},\"inner_size\":[{},{}],\
                 \"inner_position\":{inner_pos},\"outer_position\":{outer_pos},\
                 \"focused\":{},\"occluded\":{},\"active\":{active},\"content\":{content},\
                 \"fullscreen\":{},\"popups_blocked\":{},\"private\":{},\"tabs\":[{}],                 \"gpu_presented\":{},\"damage\":{}}}",
                state.frames,
                inner.width,
                inner.height,
                state.focused,
                state.occluded,
                state.shell.is_fullscreen(),
                state.shell.popups_blocked_shown(),
                state.partition.is_private(),
                tabs.join(","),
                match &state.surface {
                    super::Presenter::Remote(r) => r.presented().to_string(),
                    super::Presenter::Local(_) => "null".to_owned(),
                },
                damage_json(match &state.surface {
                    super::Presenter::Remote(r) => r.damage(),
                    super::Presenter::Local(s) => s.damage_stats(),
                }),
            ));
        }
        let audio = crate::media::audio_if_started().map_or("null".to_owned(), |a| {
            let s = a.stats();
            format!(
                "{{\"sink\":{},\"rate\":{},\"frames_mixed\":{},\"frames_played\":{},                 \"sink_underruns\":{},\"stream_underruns\":{},\"streams\":{},\"idle\":{}}}",
                json_str(a.sink_name()),
                a.output_format().sample_rate,
                s.frames_mixed,
                s.frames_played,
                s.sink_underruns,
                s.stream_underruns,
                s.streams,
                s.idle
            )
        });
        let gpu = self.gpu_host.as_ref().map_or("null".to_owned(), |h| {
            format!(
                "{{\"pid\":{},\"restarts\":{},\"given_up\":{},\"path\":{},                 \"shared_frames\":{},\"inline_frames\":{},\"begin_frames\":{},\"pacing\":{}}}",
                h.pid().map_or("null".to_owned(), |p| p.to_string()),
                h.restart_count,
                h.given_up(),
                json_str(h.description()),
                h.shared_frames,
                h.inline_frames,
                h.begin_frames,
                h.pacing(),
            )
        });
        format!(
            "{{\"pid\":{},\"windows\":[{}],\"audio\":{audio},\"gpu_process\":{gpu}}}",
            std::process::id(),
            windows.join(",")
        )
    }
}

fn pt(x: f32, y: f32) -> rustomium_gfx::Point {
    rustomium_gfx::Point::new(x, y)
}

/// A window's damage counters: frames drawn whole, in part, or not at
/// all (unchanged), and pixels drawn by the last and all frames.
fn damage_json(d: rustomium_gfx::DamageStats) -> String {
    format!(
        "{{\"frames\":{},\"full\":{},\"partial\":{},\"unchanged\":{},\"last_px\":{},\"total_px\":{}}}",
        d.frames, d.full, d.partial, d.unchanged, d.last_px, d.total_px
    )
}

fn rect_json(r: rustomium_gfx::Rect) -> String {
    format!("[{},{},{},{}]", r.x0, r.y0, r.width(), r.height())
}

/// A JSON string literal.
fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn parse(line: &str) -> Result<Command, String> {
    let line = line.trim_end_matches(['\r', '\n']);
    let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
    let nums = |n: usize| nums_of(verb, rest, n);
    Ok(match verb {
        "state" => Command::State,
        "move" => {
            let v = nums(2)?;
            Command::Move(v[0], v[1])
        }
        "click" => {
            // An optional third word names the modifiers held.
            let words: Vec<&str> = rest.split_whitespace().collect();
            let (rest, mods) = match words.as_slice() {
                [x, y, m] => (format!("{x} {y}"), parse_mods(m)?),
                _ => (rest.to_owned(), Modifiers::default()),
            };
            let v = nums_of(verb, &rest, 2)?;
            Command::Click(v[0], v[1], mods)
        }
        "rclick" => {
            let v = nums(2)?;
            Command::RightClick(v[0], v[1])
        }
        "wheel" => {
            let v = nums(3)?;
            Command::Wheel(v[0], v[1], v[2])
        }
        "key" => Command::Key(parse_key(rest.trim())?),
        "type" => Command::Type(rest.to_owned()),
        "prompt" => Command::Prompt,
        "answer" => match rest.trim() {
            "close" => Command::Answer(None),
            n => Command::Answer(Some(n.parse().map_err(|_| format!("bad button {n:?}"))?)),
        },
        "field" => {
            let (n, text) = rest.split_once(' ').unwrap_or((rest, ""));
            Command::Field(
                n.parse().map_err(|_| format!("bad field {n:?}"))?,
                text.to_owned(),
            )
        }
        "trace" => match rest.trim().split_once(' ').unwrap_or((rest.trim(), "")) {
            ("start", "") => Command::Trace(None),
            ("stop", file) if !file.trim().is_empty() => Command::Trace(Some(file.trim().into())),
            _ => return Err("use trace start or trace stop <file>".into()),
        },
        "open" if !rest.trim().is_empty() => Command::Open(rest.trim().to_owned()),
        "stop-load" => Command::StopLoad,
        "window" => Command::Window(
            rest.trim()
                .parse()
                .map_err(|_| format!("bad window {rest:?}"))?,
        ),
        "quit" => Command::Quit,
        "tasks" => Command::Tasks,
        _ => return Err(format!("unknown command {verb:?}")),
    })
}

/// `n` finite numbers separated by spaces (the arguments of `verb`).
fn nums_of(verb: &str, rest: &str, n: usize) -> Result<Vec<f32>, String> {
    let v: Vec<f32> = rest
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| format!("bad numbers {rest:?}"))?;
    if v.len() != n || v.iter().any(|x| !x.is_finite()) {
        return Err(format!("{verb} takes {n} numbers"));
    }
    Ok(v)
}

/// Modifiers such as `ctrl` or `ctrl+shift`.
fn parse_mods(spec: &str) -> Result<Modifiers, String> {
    let mut mods = Modifiers::default();
    for m in spec.split('+') {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods.ctrl = true,
            "shift" => mods.shift = true,
            "alt" => mods.alt = true,
            "meta" | "cmd" | "super" => mods.meta = true,
            other => return Err(format!("unknown modifier {other:?}")),
        }
    }
    Ok(mods)
}

/// A key spec such as `ctrl+shift+tab`, `alt+arrowleft`, `enter` or `t`.
fn parse_key(spec: &str) -> Result<KeyEvent, String> {
    let (mods, name) = match spec.rsplit_once('+') {
        Some((mods, name)) => (parse_mods(mods)?, name),
        None => (Modifiers::default(), spec),
    };
    if name.is_empty() {
        return Err("empty key".into());
    }
    let named = match name.to_ascii_lowercase().as_str() {
        "arrowleft" | "left" => Some(NamedKey::ArrowLeft),
        "arrowright" | "right" => Some(NamedKey::ArrowRight),
        "arrowup" | "up" => Some(NamedKey::ArrowUp),
        "arrowdown" | "down" => Some(NamedKey::ArrowDown),
        "home" => Some(NamedKey::Home),
        "end" => Some(NamedKey::End),
        "backspace" => Some(NamedKey::Backspace),
        "delete" => Some(NamedKey::Delete),
        "enter" | "return" => Some(NamedKey::Enter),
        "escape" | "esc" => Some(NamedKey::Escape),
        "tab" => Some(NamedKey::Tab),
        "space" => Some(NamedKey::Space),
        "pageup" => Some(NamedKey::PageUp),
        "pagedown" => Some(NamedKey::PageDown),
        "f3" => Some(NamedKey::F3),
        "f5" => Some(NamedKey::F5),
        "f6" => Some(NamedKey::F6),
        "f10" => Some(NamedKey::F10),
        "contextmenu" => Some(NamedKey::ContextMenu),
        "f11" => Some(NamedKey::F11),
        "f12" => Some(NamedKey::F12),
        _ => None,
    };
    match named {
        Some(n) => Ok(KeyEvent::named(n, mods)),
        None if name.chars().count() == 1 => Ok(KeyEvent::character(name, mods)),
        None => Err(format!("unknown key {name:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustomium_ui::Key;

    #[test]
    fn parses_commands() {
        assert_eq!(parse("state"), Ok(Command::State));
        assert_eq!(
            parse("click 10 20.5"),
            Ok(Command::Click(10.0, 20.5, Modifiers::default()))
        );
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        assert_eq!(parse("click 1 2 ctrl"), Ok(Command::Click(1.0, 2.0, ctrl)));
        assert!(parse("click 1 2 hyper").is_err());
        assert_eq!(parse("rclick 1 2"), Ok(Command::RightClick(1.0, 2.0)));
        assert_eq!(
            parse("wheel 1 2 -300"),
            Ok(Command::Wheel(1.0, 2.0, -300.0))
        );
        assert_eq!(parse("type a b"), Ok(Command::Type("a b".into())));
        assert_eq!(parse("quit\r"), Ok(Command::Quit));
        assert_eq!(parse("tasks"), Ok(Command::Tasks));
        assert_eq!(parse("answer 1"), Ok(Command::Answer(Some(1))));
        assert_eq!(parse("answer close"), Ok(Command::Answer(None)));
        assert_eq!(parse("field 1 a b"), Ok(Command::Field(1, "a b".into())));
        assert_eq!(parse("trace start"), Ok(Command::Trace(None)));
        assert_eq!(
            parse("trace stop C:/t/a b.json"),
            Ok(Command::Trace(Some("C:/t/a b.json".into())))
        );
        assert!(parse("trace stop").is_err());
        assert_eq!(parse("stop-load"), Ok(Command::StopLoad));
        assert_eq!(parse("window 1"), Ok(Command::Window(1)));
        assert!(parse("window x").is_err());
        assert_eq!(
            parse("open https://example.com/"),
            Ok(Command::Open("https://example.com/".into()))
        );
        assert!(parse("open").is_err());
        assert!(parse("trace").is_err());
        assert!(parse("answer x").is_err());
        assert!(parse("click 1").is_err());
        assert!(parse("click 1 NaN").is_err());
        assert!(parse("bogus").is_err());
    }

    #[test]
    fn parses_keys() {
        let k = parse_key("ctrl+shift+tab").expect("valid");
        assert_eq!(k.key, Key::Named(NamedKey::Tab));
        assert!(k.mods.ctrl && k.mods.shift && !k.mods.alt);
        let k = parse_key("ctrl+t").expect("valid");
        assert!(k.is_char('t') && k.mods.ctrl && k.text.is_none());
        let k = parse_key("x").expect("valid");
        assert_eq!(k.text.as_deref(), Some("x"));
        assert_eq!(
            parse_key("alt+left").expect("valid").key,
            Key::Named(NamedKey::ArrowLeft)
        );
        assert!(parse_key("hyper+x").is_err());
        assert!(parse_key("ctrl+").is_err());
        assert!(parse_key("nosuchkey").is_err());
    }

    #[test]
    fn escapes_json() {
        assert_eq!(json_str("a\"b\\c\n\u{1}"), "\"a\\\"b\\\\c\\n\\u0001\"");
    }
}
