use std::fs::File;
use std::io::Write;

use crossterm::event::{
    KeyCode::{self, *},
    KeyEvent, KeyModifiers, MouseEventKind,
};
use ratatui::{Terminal, backend::TestBackend};

use super::*;

fn demo() -> State {
    State::new(View {
        id: "33dee27cabcdef".into(),
        cwd: "/home/dev/freehand".into(),
        model: "gpt-6.1-sol".into(),
        effort: "high".into(),
        meter: "2k / 128k   $0.005".into(),
        commands: [
            ("model", "Switch model"),
            ("resume", "Open a session"),
            ("review", "Review changes"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect(),
        ..View::default()
    })
}

fn press(state: &mut State, key: KeyCode) -> Effect {
    state.key(KeyEvent::from(key))
}

fn ctrl(state: &mut State, c: char) -> Effect {
    state.key(KeyEvent::new(Char(c), KeyModifiers::CONTROL))
}

fn screen(state: &mut State, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| state.render(frame)).unwrap();
    terminal
        .backend()
        .buffer()
        .content
        .chunks(usize::from(width))
        .map(|row| {
            row.iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn trust_requires_an_explicit_key() {
    let mut app = demo();
    app.view.trust = Some("/work/shop".into());
    let snapshot = screen(&mut app, 80, 24);
    for text in ["Trust this folder?", "/work/shop", "No sandbox", "[N]"] {
        assert!(snapshot.contains(text));
    }
    app.paste("y\n");
    assert_eq!(press(&mut app, Enter), Effect::None);
    assert_eq!(press(&mut app, Esc), Effect::Send(Action::Trust(false)));
    assert_eq!(
        press(&mut app, Char('y')),
        Effect::Send(Action::Trust(true))
    );
    assert!(app.draft().is_empty());
}

#[test]
fn terminal_cursor_follows_the_insertion_point_across_reflow_and_focus_changes() {
    let mut app = demo();
    let mut terminal = Terminal::new(TestBackend::new(20, 7)).unwrap();
    app.paste("first\nabcdefghijklmnop界x");
    press(&mut app, Left);
    // The narrow viewport wraps the draft and scrolls its first line out of view.
    for (width, height) in [(20, 7), (60, 12)] {
        terminal.backend_mut().resize(width, height);
        terminal.draw(|frame| app.render(frame)).unwrap();
        let pos = terminal.get_cursor_position().unwrap();
        assert!(terminal.backend().cursor_visible());
        let cell = &terminal.backend().buffer()[pos];
        assert_eq!(cell.symbol(), "x");
        assert_eq!(cell.bg, ratatui::style::Color::Reset);
    }

    ctrl(&mut app, 'f');
    press(&mut app, Char('q'));
    terminal.draw(|frame| app.render(frame)).unwrap();
    let pos = terminal.get_cursor_position().unwrap();
    assert!(terminal.backend().cursor_visible());
    assert_eq!(
        terminal.backend().buffer()[(pos.x - 1, pos.y)].symbol(),
        "q"
    );
}

#[test]
fn keyboard_paste_history_and_drafts() {
    let mut app = demo();
    let snapshot = screen(&mut app, 80, 24);
    assert!(snapshot.contains("Freehand") && snapshot.contains("? shortcuts"));
    app.paste("fix 🚀\r\n/quit");
    ctrl(&mut app, 'j');
    app.paste("世界");
    let expected = "fix 🚀\n/quit\n世界";
    assert_eq!(
        press(&mut app, Enter),
        Effect::Send(Action::Submit(expected.into()))
    );
    app.paste("draft");
    press(&mut app, Up);
    assert_eq!(app.draft(), expected);
    press(&mut app, Down);
    assert_eq!(app.draft(), "draft");
    ctrl(&mut app, 'r');
    press(&mut app, Char('🚀'));
    press(&mut app, Enter);
    assert_eq!(app.draft(), expected);
    assert_eq!(ctrl(&mut app, 'g'), Effect::External(External::Edit(None)));
}

#[test]
fn rewind_respects_drafts_and_cancel_and_forgets_discarded_input() {
    let mut app = demo();
    app.update(Update::Append(Entry::User("previous".into())));
    app.paste("unsent");
    assert_eq!(press(&mut app, Esc), Effect::None);
    assert_eq!(app.draft(), "unsent");
    assert_eq!(press(&mut app, Esc), Effect::None);
    assert!(app.draft().is_empty());
    app.update(Update::Confirm {
        title: "Confirm".into(),
        choices: vec![("Quit", "", Action::Quit)],
    });
    press(&mut app, Up);
    assert_eq!(press(&mut app, Enter), Effect::None);
    assert!(screen(&mut app, 40, 12).contains("previous"));
    app.paste("discard me");
    press(&mut app, Enter);
    app.update(Update::Rewound {
        view: demo().view,
        draft: "previous".into(),
    });
    press(&mut app, Up);
    assert_eq!(app.draft(), "previous");
    ctrl(&mut app, 'r');
    assert!(!screen(&mut app, 70, 15).contains("discard me"));
}

#[test]
fn ctrl_u_clears_only_the_current_line_before_the_cursor() {
    let mut app = demo();
    app.paste("keep\nremove 界!");
    press(&mut app, Left);
    ctrl(&mut app, 'u');
    assert_eq!(app.draft(), "keep\n!");
    ctrl(&mut app, 'u');
    assert_eq!(app.draft(), "keep\n!");
}

#[test]
fn menu_shortcuts_choose_the_next_or_previous_command() {
    for (key, expected) in [
        ('j', "/resume"),
        ('n', "/resume"),
        ('k', "/review"),
        ('p', "/review"),
    ] {
        let mut app = demo();
        press(&mut app, Char('/'));
        ctrl(&mut app, key);
        press(&mut app, Tab);
        assert_eq!(app.draft(), expected, "Ctrl-{key}");
    }
}

#[test]
fn completion_keeps_typed_names_and_distinguishes_choose_from_insert() {
    let mut app = demo();
    for c in "/re".chars() {
        press(&mut app, Char(c));
    }
    let snapshot = screen(&mut app, 65, 15);
    assert!(snapshot.contains("Review changes"));
    press(&mut app, Down);
    assert_eq!(press(&mut app, Tab), Effect::None);
    assert_eq!(app.draft(), "/review");
    assert_eq!(
        press(&mut app, Enter),
        Effect::Send(Action::Submit("/review".into()))
    );
    app.update(Update::Pick {
        command: "/model".into(),
        options: vec![("example".into(), "".into())],
    });
    app.paste("local-model");
    assert_eq!(
        press(&mut app, Enter),
        Effect::Send(Action::Submit("/model local-model".into()))
    );
    let tmp = tempfile::tempdir().unwrap();
    File::create(tmp.path().join("rust.md")).unwrap();
    app.view.cwd = tmp.path().display().to_string();
    for c in "read @ru".chars() {
        press(&mut app, Char(c));
    }
    assert_eq!(press(&mut app, Tab), Effect::None);
    assert_eq!(app.draft(), "read @rust.md ");
}

#[test]
fn tool_state_stream_interrupt_and_finish() {
    let mut app = demo();
    app.update(Update::Append(Entry::User("Check the build".into())));
    app.update(Update::Busy(true));
    app.update(Update::Delta("Checking **Rust**".into()));
    assert!(screen(&mut app, 72, 16).contains("Checking Rust"));
    app.update(Update::Append(Entry::Assistant("Checking **Rust**".into())));
    let mut file = tempfile::NamedTempFile::new().unwrap();
    writeln!(file, "$ cargo check\nCompiling freehand").unwrap();
    app.update(Update::ToolStart {
        command: "cargo check".into(),
        description: "Check workspace".into(),
        output: Some(file.path().to_owned()),
    });
    ctrl(&mut app, 'o');
    app.tick();
    let snapshot = screen(&mut app, 72, 20);
    assert!(snapshot.contains("Compiling freehand"));
    assert_eq!(snapshot.matches("Checking Rust").count(), 1);
    assert_eq!(press(&mut app, Esc), Effect::Send(Action::Cancel));
    assert_eq!(ctrl(&mut app, 'c'), Effect::Send(Action::Cancel));
    ctrl(&mut app, 'o');
    app.update(Update::ToolEnd("Build failed\n[exit 1, 1.0s]".into()));
    app.update(Update::Busy(false));
    let snapshot = screen(&mut app, 72, 20);
    assert!(snapshot.contains("Build failed") && !snapshot.contains("Esc stop"));
    assert_eq!(ctrl(&mut app, 'd'), Effect::Send(Action::Quit));
}

#[test]
fn wheel_keeps_position_while_streaming_and_follows_again_at_bottom() {
    use MouseEventKind::{Moved, ScrollDown, ScrollUp};
    let mut app = demo();
    app.update(Update::Busy(true));
    app.update(Update::Delta(
        "first\n\nsecond\n\nthird\n\nfourth\n\nfifth".into(),
    ));
    assert!(screen(&mut app, 60, 12).contains("fifth"));
    assert!(!app.mouse(Moved));
    assert!(!app.mouse(ScrollDown));
    assert!(app.mouse(ScrollUp));
    let before = screen(&mut app, 60, 12);
    app.update(Update::Delta("\n\nsixth".into()));
    let after = screen(&mut app, 60, 12);
    assert!(before.lines().take(7).eq(after.lines().take(7)));
    assert!(!after.contains("sixth"));
    assert!(app.mouse(ScrollDown));
    assert!(app.mouse(ScrollDown));
    assert!(!app.mouse(ScrollDown));
    app.update(Update::Delta("\n\nseventh".into()));
    assert!(screen(&mut app, 60, 12).contains("seventh"));
}

#[test]
fn scrolling_search_and_resize_are_stable() {
    let mut app = demo();
    for i in 0..20 {
        app.update(Update::Append(Entry::Assistant(format!("Paragraph {i}"))));
    }
    assert!(screen(&mut app, 48, 14).contains("Paragraph 19"));
    press(&mut app, PageUp);
    let snapshot = screen(&mut app, 48, 14);
    app.update(Update::Append(Entry::Assistant("New text".into())));
    assert_eq!(screen(&mut app, 48, 14), snapshot);
    ctrl(&mut app, 'f');
    app.paste("Paragraph 2");
    press(&mut app, Enter);
    assert!(screen(&mut app, 48, 14).contains("Paragraph 2"));
    press(&mut app, End);
    assert!(screen(&mut app, 48, 14).contains("New text"));
    app.paste("🦀".repeat(100).as_str());
    for (w, h) in [(14, 5), (1, 1), (38, 12), (120, 42)] {
        screen(&mut app, w, h);
    }
}

#[test]
fn narrow_trust_and_busy_keyboard_controls() {
    let mut app = demo();
    app.view.trust = Some("/work/folder".into());
    let screen = screen(&mut app, 38, 12);
    for text in [
        "Trust this folder?",
        "/work/folder",
        "No sandbox",
        "[Y]",
        "[N]",
    ] {
        assert!(screen.contains(text));
    }
    assert_eq!(ctrl(&mut app, 'y'), Effect::None);
    app.update(Update::Reset(demo().view));
    app.update(Update::Busy(true));
    assert_eq!(ctrl(&mut app, 'd'), Effect::None);
    assert_eq!(ctrl(&mut app, 'd'), Effect::Send(Action::Quit));
    assert_eq!(app.update(Update::Quit), Effect::Quit);
}

#[test]
fn model_picker_retains_draft_and_applies_theme() {
    let mut app = demo();
    app.update(Update::Prefill("draft".into()));
    let key = KeyEvent::new(Char('p'), KeyModifiers::ALT);
    assert_eq!(app.key(key), Effect::Send(Action::Submit("/model".into())));
    app.update(Update::Pick {
        command: "model".into(),
        options: vec![("old".into(), "".into()), ("new".into(), "".into())],
    });
    app.paste("old");
    ctrl(&mut app, 'u');
    press(&mut app, Down);
    assert_eq!(
        press(&mut app, Enter),
        Effect::Send(Action::Submit("/model new".into()))
    );
    let mut next = demo().view;
    next.model = "new".into();
    app.update(Update::Reset(next));
    assert_eq!(app.draft(), "draft");
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.update(Update::Theme("dark".into()));
    terminal.draw(|frame| app.render(frame)).unwrap();
    let dark = terminal.backend().buffer()[(2, 0)].fg;
    app.update(Update::Theme("light".into()));
    terminal.draw(|frame| app.render(frame)).unwrap();
    assert_ne!(terminal.backend().buffer()[(2, 0)].fg, dark);
    assert_eq!(app.view.model, "new");
}

#[test]
fn markdown_literal_shell_and_successful_commands() {
    let mut app = demo();
    app.update(Update::Append(Entry::Assistant(
        "### Result\n\nSee **this** and `that`.".into(),
    )));
    app.update(Update::Append(Entry::Tool {
        command: "pwd".into(),
        description: "Locate project".into(),
        result: "/tmp/**literal**\n[exit 0, 0.1s]".into(),
    }));
    let folded = screen(&mut app, 60, 20);
    assert!(folded.contains("Result"));
    assert!(folded.contains("See this and that."));
    assert!(folded.contains("Locate project"));
    assert!(!folded.contains("literal"));
    ctrl(&mut app, 'o');
    assert!(screen(&mut app, 60, 20).contains("/tmp/**literal**"));
    app.paste("!!echo ok");
    assert!(screen(&mut app, 80, 24).contains("Private shell"));
    assert_eq!(
        press(&mut app, Enter),
        Effect::Send(Action::Submit("!!echo ok".into()))
    );
}

#[test]
fn account_handoff_uses_only_chatgpt() {
    for (login, cmd) in [(true, "login"), (false, "logout")] {
        let mut state = demo();
        assert_eq!(
            state.update(Update::Account { login }),
            Effect::External(External::Account { login })
        );
        let command = account_command(login).unwrap();
        assert_eq!(command.as_std().get_args().collect::<Vec<_>>(), vec![cmd]);
        assert!(state.view.history.is_empty());
    }
}
#[test]
fn local_command_output_is_visible_without_expanding_agent_commands() {
    let mut app = demo();
    app.update(Update::ToolStart {
        command: "pwd".into(),
        description: "Private shell".into(),
        output: None,
    });
    app.update(Update::ToolEnd("/tmp/example\n[exit 0, 0.1s]".into()));
    assert!(screen(&mut app, 80, 24).contains("/tmp/example"));
    assert!(!app.expanded);
}
