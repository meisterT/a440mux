//! Drives the app without a window: keys, paste, mouse and dialogs go in, and what each host
//! receives comes out.

use std::sync::Mutex;

use fleet_inventory::demo_local_hosts;
use fleet_transport::{
    ConnectionSpec, CredentialField, CredentialPurpose, CredentialReply, CredentialRequest,
    PtySize, Transport, TransportError, TransportEvent, TransportHandle, TransportSession,
};
use tokio::sync::oneshot;
use winit::event::MouseScrollDelta;
use winit::keyboard::SmolStr;

use super::*;

const CTRL: ModifiersState = ModifiersState::CONTROL;
const SHIFT: ModifiersState = ModifiersState::SHIFT;
const ALT: ModifiersState = ModifiersState::ALT;
const NONE: ModifiersState = ModifiersState::empty();

/// What each host received, by alias.
type Received = Arc<Mutex<HashMap<String, Vec<u8>>>>;

struct RecordingTransport(Received);

struct RecordingHandle {
    alias: String,
    received: Received,
    /// Keeps the session connected.
    _events: mpsc::UnboundedSender<TransportEvent>,
}

impl TransportHandle for RecordingHandle {
    fn write(&self, data: &[u8]) -> Result<(), TransportError> {
        let mut received = self.received.lock().unwrap();
        received
            .entry(self.alias.clone())
            .or_default()
            .extend_from_slice(data);
        Ok(())
    }

    fn resize(&self, _size: PtySize) -> Result<(), TransportError> {
        Ok(())
    }

    fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl Transport for RecordingTransport {
    async fn connect(
        &self,
        spec: &ConnectionSpec,
        _size: PtySize,
    ) -> Result<TransportSession, TransportError> {
        let (tx, events) = mpsc::unbounded_channel();
        let handle = Arc::new(RecordingHandle {
            alias: spec.alias.clone(),
            received: Arc::clone(&self.0),
            _events: tx,
        });
        Ok(TransportSession { handle, events })
    }
}

struct TestApp {
    app: FleetApp,
    received: Received,
}

impl TestApp {
    /// Connected panes `node-01`, `node-02`, ... in a grid, with all of them as targets.
    fn new(panes: usize) -> Self {
        let rt = Runtime::new().unwrap();
        let received = Received::default();
        let transport = Arc::new(RecordingTransport(Arc::clone(&received)));
        let hosts = demo_local_hosts(panes);
        let mut fleet = FleetManager::new(transport, hosts, PtySize::default(), 1000).unwrap();
        rt.block_on(fleet.connect_all());
        let mut app = FleetApp::new(rt, fleet, AppConfig::default(), CliOverrides::default());
        app.clipboard = Clipboard::Fake {
            text: String::new(),
            primary: String::new(),
        };
        app.test_size = Some((1400.0, 900.0));
        let mut test = Self { app, received };
        test.draw();
        test
    }

    fn draw(&mut self) {
        self.app.poll_background();
        self.app.build_frame();
    }

    fn id(&self, pane: usize) -> SessionId {
        self.app.fleet.sessions[pane].id
    }

    fn output(&self, pane: usize, bytes: &str) {
        let mut inner = self.app.fleet.sessions[pane].inner.lock().unwrap();
        inner.terminal.write_bytes(bytes.as_bytes());
    }

    /// Press a key as winit reports it on a US keyboard.
    fn press(&mut self, mods: ModifiersState, key: impl Into<TestKey>) {
        self.press_key(mods, key, false);
    }

    fn press_key(&mut self, mods: ModifiersState, key: impl Into<TestKey>, repeat: bool) {
        self.app.modifiers = mods;
        let (key, unshifted) = match key.into() {
            TestKey::Named(n) => (Key::Named(n), Key::Named(n)),
            TestKey::Char(c) => {
                let typed = if mods.shift_key() {
                    c.to_ascii_uppercase()
                } else {
                    c
                };
                let key = |c: char| Key::Character(SmolStr::new(c.to_string()));
                (key(typed), key(c))
            }
        };
        let text = match &key {
            Key::Character(c) if !mods.control_key() => Some(c.to_string()),
            Key::Named(NamedKey::Enter) => Some("\r".to_string()),
            Key::Named(NamedKey::Space) => Some(" ".to_string()),
            _ => None,
        };
        self.app
            .handle_key(&key, Some(&unshifted), text.as_deref(), repeat);
        self.app.modifiers = NONE;
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.press(NONE, c);
        }
    }

    /// What each pane's host received since the last call.
    fn take_received(&self) -> Vec<String> {
        let mut received = self.received.lock().unwrap();
        let text = |alias: &str, received: &mut HashMap<String, Vec<u8>>| {
            String::from_utf8(received.remove(alias).unwrap_or_default()).unwrap()
        };
        let sessions = &self.app.fleet.sessions;
        sessions
            .iter()
            .map(|s| text(&s.host.alias, &mut received))
            .collect()
    }

    fn set_clipboard(&mut self, text: &str, primary: &str) {
        self.app.clipboard = Clipboard::Fake {
            text: text.into(),
            primary: primary.into(),
        };
    }

    /// Move the pointer to the middle of a cell.
    fn point_at(&mut self, pane: usize, col: u16, row: u16) {
        let id = self.id(pane);
        let layout = self.app.last_layout.as_ref().unwrap();
        let content = layout
            .panes
            .iter()
            .find(|p| p.session_id == id)
            .unwrap()
            .content;
        let x = content.x + (f32::from(col) + 0.5) * self.app.atlas.cell_width;
        let y = content.y + (f32::from(row) + 0.5) * self.app.atlas.cell_height;
        self.app.mouse_moved(x, y);
    }

    fn show_login(
        &mut self,
        reusable: bool,
        labels: &[&str],
    ) -> oneshot::Receiver<CredentialReply> {
        let (reply, answer) = oneshot::channel();
        let fields = labels
            .iter()
            .map(|l| CredentialField {
                label: l.to_string(),
                echo: false,
            })
            .collect();
        let request = CredentialRequest {
            alias: "web".into(),
            user: "ops".into(),
            hostname: "web.example.org".into(),
            port: 22,
            purpose: CredentialPurpose::Password,
            instructions: "Welcome".into(),
            fields,
            retry: true,
            reusable,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(CredentialChallenge { request, reply })
            .ok()
            .unwrap();
        self.app.credential_rx = Some(rx);
        self.draw();
        assert!(self.app.login_dialog.is_some());
        answer
    }

    fn end_grace_period(&mut self) {
        self.app.login_dialog.as_mut().unwrap().end_grace_period();
    }
}

enum TestKey {
    Char(char),
    Named(NamedKey),
}

impl From<char> for TestKey {
    fn from(c: char) -> Self {
        Self::Char(c)
    }
}

impl From<NamedKey> for TestKey {
    fn from(k: NamedKey) -> Self {
        Self::Named(k)
    }
}

// --- Keys ---

#[test]
fn typing_reaches_exactly_the_targets() {
    let mut t = TestApp::new(3);
    t.type_text("ls");
    t.press(NONE, NamedKey::Enter);
    assert_eq!(t.take_received(), ["ls\r", "ls\r", "ls\r"]);

    t.app.fleet.focused = Some(t.id(1));
    t.app.fleet.scope = BroadcastScope::Single;
    t.type_text("a");
    assert_eq!(t.take_received(), ["", "a", ""]);

    t.app.fleet.scope = BroadcastScope::Subset([t.id(0), t.id(2)].into());
    t.press(CTRL, 'c');
    assert_eq!(t.take_received(), ["\x03", "", "\x03"]);
}

#[test]
fn keys_are_encoded_for_each_program() {
    let mut t = TestApp::new(2);
    t.output(1, "\x1b[?1h"); // application cursor keys, as in vim
    t.press(NONE, NamedKey::ArrowUp);
    assert_eq!(t.take_received(), ["\x1b[A", "\x1bOA"]);
}

#[test]
fn app_shortcuts_never_reach_the_hosts() {
    let mut t = TestApp::new(4);
    for key in ['b', 'k', 'n', 'd', 't', 'r', 'c', 'v', 'f', '/'] {
        t.press(CTRL | SHIFT, key);
        t.app.input_focus = InputFocus::Terminal;
        t.app.show_help = false;
    }
    for key in [
        NamedKey::ArrowLeft,
        NamedKey::ArrowRight,
        NamedKey::ArrowUp,
        NamedKey::ArrowDown,
    ] {
        t.press(ALT, key);
    }
    for key in ['1', '2', '3'] {
        t.press(ALT, key);
    }
    for key in ['f', 'o', 'd'] {
        t.press(CTRL | ALT, key);
    }
    t.press(NONE, NamedKey::F1);
    t.press(NONE, NamedKey::Escape);
    assert_eq!(t.take_received(), ["", "", "", ""]);
}

#[test]
fn text_fields_and_help_keep_the_keys() {
    let mut t = TestApp::new(2);
    t.press(CTRL | SHIFT, 'f');
    t.type_text("rm -rf");
    assert_eq!(t.app.search_input.text, "rm -rf");
    t.press(NONE, NamedKey::Escape);

    t.press(CTRL | SHIFT, 'k');
    t.type_text("node");
    assert_eq!(t.app.launcher_input.text, "node");
    t.press(NONE, NamedKey::Escape);

    t.press(NONE, NamedKey::F1);
    t.type_text("abc");
    t.press(NONE, NamedKey::Escape);
    assert_eq!(t.take_received(), ["", ""]);

    // And back to normal.
    t.type_text("x");
    assert_eq!(t.take_received(), ["x", "x"]);
}

#[test]
fn holding_a_shortcut_does_not_repeat_it() {
    let mut t = TestApp::new(3);
    t.press(CTRL | SHIFT, 'w');
    for _ in 0..5 {
        t.press_key(CTRL | SHIFT, 'w', true);
    }
    assert_eq!(t.app.fleet.sessions.len(), 2);

    t.press(CTRL | SHIFT, 'q');
    t.press_key(CTRL | SHIFT, 'q', true);
    assert!(!t.app.should_quit, "quitting takes two separate presses");
    t.press(CTRL | SHIFT, 'q');
    assert!(t.app.should_quit);
}

// --- Paste ---

#[test]
fn paste_reaches_the_targets_as_each_program_wants_it() {
    let mut t = TestApp::new(3);
    t.output(1, "\x1b[?2004h"); // bracketed paste
    t.app.fleet.scope = BroadcastScope::Subset([t.id(0), t.id(1)].into());
    t.set_clipboard("one\ntwo\r\n\x1b[201~three", "");
    t.press(CTRL | SHIFT, 'v');
    assert_eq!(
        t.take_received(),
        [
            "one\rtwo\r[201~three",
            // Without the escape character, the text cannot end the bracket early.
            "\x1b[200~one\ntwo\r\n[201~three\x1b[201~",
            ""
        ]
    );
}

#[test]
fn paste_goes_to_the_open_text_field() {
    let mut t = TestApp::new(2);
    t.set_clipboard("two\nlines", "");
    t.press(CTRL | SHIFT, 'f');
    t.press(CTRL | SHIFT, 'v');
    assert_eq!(t.app.search_input.text, "two lines");
    t.press(NONE, NamedKey::Escape);
    t.press(CTRL | SHIFT, 'k');
    t.press(CTRL | SHIFT, 'v');
    assert_eq!(t.app.launcher_input.text, "two lines");
    assert_eq!(t.take_received(), ["", ""]);
}

#[test]
fn middle_click_pastes_only_into_the_pane_under_the_pointer() {
    let mut t = TestApp::new(3);
    t.set_clipboard("clipboard", "selected");
    t.point_at(1, 5, 5);
    t.app.mouse_pressed(MouseButton::Middle);
    assert_eq!(t.take_received(), ["", "selected", ""]);

    t.app.show_help = true;
    t.app.mouse_pressed(MouseButton::Middle);
    assert_eq!(t.take_received(), ["", "", ""]);
}

// --- Mouse ---

const MOUSE_ON: &str = "\x1b[?1002h\x1b[?1006h";

#[test]
fn mouse_goes_to_the_program_under_the_pointer() {
    let mut t = TestApp::new(3);
    t.output(0, MOUSE_ON);
    t.output(1, MOUSE_ON);
    t.point_at(1, 4, 2);
    t.app.mouse_pressed(MouseButton::Left);
    assert_eq!(t.app.fleet.focused, Some(t.id(1)));
    t.point_at(1, 6, 2);
    t.point_at(1, 6, 2);
    // Outside of the pane, the drag stays at its edge.
    t.app.mouse_moved(0.0, 0.0);
    t.app.mouse_released(MouseButton::Left);
    t.point_at(1, 0, 0);
    t.app.mouse_pressed(MouseButton::Right);
    t.app.mouse_released(MouseButton::Right);
    let expected = concat!(
        "\x1b[<0;5;3M",
        "\x1b[<32;7;3M",
        "\x1b[<32;1;1M",
        "\x1b[<0;1;1m",
        "\x1b[<2;1;1M",
        "\x1b[<2;1;1m",
    );
    assert_eq!(t.take_received(), ["", expected, ""]);
    assert!(t.app.selection.is_none());

    t.point_at(1, 4, 2);
    t.app.mouse_wheel(MouseScrollDelta::LineDelta(0.0, 1.0));
    t.app.mouse_wheel(MouseScrollDelta::LineDelta(0.0, -2.0));
    let expected = "\x1b[<64;5;3M\x1b[<65;5;3M\x1b[<65;5;3M";
    assert_eq!(t.take_received(), ["", expected, ""]);

    // A fine wheel sends parts of a notch.
    for _ in 0..8 {
        t.app.mouse_wheel(MouseScrollDelta::LineDelta(0.0, 0.25));
    }
    let expected = "\x1b[<64;5;3M\x1b[<64;5;3M";
    assert_eq!(t.take_received(), ["", expected, ""]);
}

#[test]
fn mouse_stays_in_the_app_with_shift_or_without_a_listening_program() {
    let mut t = TestApp::new(2);
    t.output(0, "hello world");
    t.output(1, MOUSE_ON);
    t.output(1, "hello world");
    for (pane, mods) in [(0, NONE), (1, SHIFT)] {
        t.app.modifiers = mods;
        t.point_at(pane, 0, 0);
        t.app.mouse_pressed(MouseButton::Left);
        t.point_at(pane, 4, 0);
        t.app.mouse_released(MouseButton::Left);
        let selected = t
            .app
            .selection
            .and_then(|s| t.app.extract_selection_text(s));
        assert_eq!(selected.as_deref(), Some("hello"));
    }
    t.app.modifiers = NONE;

    // Ctrl+Click picks targets, even over such a program.
    t.app.modifiers = CTRL;
    t.point_at(1, 1, 1);
    t.app.mouse_pressed(MouseButton::Left);
    t.app.mouse_released(MouseButton::Left);
    t.app.modifiers = NONE;
    assert!(matches!(&t.app.fleet.scope, BroadcastScope::Subset(s) if s.contains(&t.id(1))));

    // No clicks through an open dialog.
    t.app.show_help = true;
    t.app.mouse_pressed(MouseButton::Right);
    assert_eq!(t.take_received(), ["", ""]);
}

// --- Login dialog ---

#[test]
fn a_typed_password_only_reaches_the_login() {
    let mut t = TestApp::new(2);
    let mut answer = t.show_login(true, &["Password"]);
    // Still meant for the terminal when the dialog popped up.
    t.type_text("x");
    t.press(NONE, NamedKey::Enter);
    t.end_grace_period();
    t.set_clipboard("cret\n", "");
    t.type_text("se");
    t.press(CTRL, 'v');
    t.draw();
    let shown = t.app.login_dialog.as_ref().unwrap().field_text(0, 40);
    assert_eq!(shown, "••••••▏");
    t.press(NONE, NamedKey::Enter);

    let Ok(CredentialReply::Answer { values, reuse }) = answer.try_recv() else {
        panic!("no answer");
    };
    assert_eq!(values[0].as_str(), "secret");
    assert!(!reuse);
    assert!(t.app.login_dialog.is_none());
    assert_eq!(t.take_received(), ["", ""]);
}

#[test]
fn login_dialog_keys_and_buttons() {
    let mut t = TestApp::new(1);
    let mut answer = t.show_login(true, &["Password"]);
    t.end_grace_period();
    t.press(CTRL, NamedKey::Enter);
    let reply = answer.try_recv();
    assert!(matches!(
        reply,
        Ok(CredentialReply::Answer { reuse: true, .. })
    ));

    // A code that only works once cannot be reused. Enter first goes through all fields.
    let mut answer = t.show_login(false, &["Password", "Code"]);
    t.end_grace_period();
    t.type_text("a");
    t.press(NONE, NamedKey::Enter);
    assert!(answer.try_recv().is_err());
    t.type_text("b");
    t.press(CTRL, NamedKey::Enter);
    let Ok(CredentialReply::Answer { values, reuse }) = answer.try_recv() else {
        panic!("no answer");
    };
    let values: Vec<&str> = values.iter().map(|v| v.as_str()).collect();
    assert_eq!((values.as_slice(), reuse), (["a", "b"].as_slice(), false));

    let mut answer = t.show_login(true, &["Password"]);
    t.end_grace_period();
    t.press(SHIFT, NamedKey::Escape);
    let reply = answer.try_recv();
    assert!(matches!(reply, Ok(CredentialReply::Skip { all: true })));

    let mut answer = t.show_login(true, &["Password"]);
    let skip = LoginAction::Skip { all: false };
    let button = t.app.login_buttons.iter().find(|(_, a)| *a == skip);
    let rect = button.unwrap().0;
    t.app.mouse_moved(rect.x + 2.0, rect.y + 2.0);
    t.app.mouse_pressed(MouseButton::Left);
    let reply = answer.try_recv();
    assert!(matches!(reply, Ok(CredentialReply::Skip { all: false })));
}

// --- Search and diff ---

#[test]
fn search_finds_new_output_too() {
    let mut t = TestApp::new(2);
    t.output(0, "Error one\r\n");
    t.press(CTRL | SHIFT, 'f');
    t.type_text("error");
    assert_eq!(t.app.search_hits, [(t.id(0), 0)]);
    t.output(1, "\r\nsecond ERROR\r\n");
    t.press(NONE, NamedKey::Enter);
    assert_eq!(t.app.search_hits, [(t.id(0), 0), (t.id(1), 1)]);
    t.press(NONE, NamedKey::Enter);
    assert_eq!(t.app.fleet.focused, Some(t.id(1)));
}

#[test]
fn outliers_follow_the_output() {
    let mut t = TestApp::new(4);
    for pane in 0..4 {
        t.output(pane, "version 1\r\n");
    }
    t.draw();
    assert!(t.app.visible_outlier_ids.is_empty());
    t.output(2, "failed\r\n");
    t.draw();
    assert_eq!(t.app.visible_outlier_ids, [t.id(2)].into());
    assert_eq!(t.app.pane_diff_counts.get(&t.id(2)), Some(&1));
    for pane in [0, 1, 3] {
        t.output(pane, "failed\r\n");
    }
    t.draw();
    assert!(t.app.visible_outlier_ids.is_empty());
}

#[test]
fn every_view_draws() {
    let mut t = TestApp::new(5);
    for pane in 0..5 {
        t.output(pane, "\x1b[31mred\x1b[0m and ⣿ wide 漢字\r\n");
    }
    let answer = t.show_login(true, &["Password"]);
    drop(answer);
    for mode in [ViewMode::Grid, ViewMode::FocusFilmstrip, ViewMode::Merge] {
        t.app.set_view_mode(mode);
        for focus in [
            InputFocus::Terminal,
            InputFocus::SearchBar,
            InputFocus::Launcher,
        ] {
            t.app.input_focus = focus;
            for help in [false, true] {
                t.app.show_help = help;
                t.draw();
                assert!(!t.app.last_layout.as_ref().unwrap().panes.is_empty());
            }
        }
    }
    assert!(t.app.login_dialog.is_none(), "nobody waits for it any more");
}
