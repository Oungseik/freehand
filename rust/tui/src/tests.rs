use std::fs::{self, File};
use std::io::Write;

use crossterm::event::{
    KeyCode::{self, *},
    KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{Terminal, backend::TestBackend};

use super::*;
use freehand_core::questions::Answer::{self, Choice, Text};

fn demo() -> State {
    let view = View {
        id: "33dee27cabcdef".into(),
        cwd: "/home/dev/freehand".into(),
        model: "gpt-6.3-astra".into(),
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
    };
    State::new(view, None)
}

fn press(state: &mut State, key: KeyCode) -> Effect {
    state.key(KeyEvent::from(key))
}

fn ctrl(state: &mut State, c: char) -> Effect {
    state.key(KeyEvent::new(Char(c), KeyModifiers::CONTROL))
}

fn mouse(kind: MouseEventKind, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        row,
        column: 6,
        modifiers: KeyModifiers::NONE,
    }
}

fn click(app: &mut State, screen: &str, label: &str) -> usize {
    let row = screen
        .lines()
        .position(|line| line.contains(label))
        .unwrap();
    app.mouse(mouse(MouseEventKind::Down(MouseButton::Left), row as u16));
    app.mouse(mouse(MouseEventKind::Up(MouseButton::Left), row as u16));
    row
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

// A 1x1 GIF with two palette entries.
fn gif(red: u8) -> Vec<u8> {
    let mut bytes =
        b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;".to_vec();
    bytes[13] = red;
    bytes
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
    app.attach(gif(0)).unwrap();
    press(&mut app, Up);
    assert_eq!(app.draft(), expected);
    assert!(!screen(&mut app, 80, 24).contains("[Image"));
    press(&mut app, Down);
    assert_eq!(app.draft(), "draft");
    assert!(screen(&mut app, 80, 24).contains("[Image #1]"));
    ctrl(&mut app, 'r');
    press(&mut app, Char('🚀'));
    press(&mut app, Enter);
    assert_eq!(app.draft(), expected);
    assert_eq!(ctrl(&mut app, 'g'), Effect::External(External::Edit(None)));
}

#[test]
fn empty_paste_only_reads_the_clipboard_in_the_prompt() {
    let mut app = demo();
    app.view.trust = Some("/work".into());
    app.paste("");
    assert!(app.clipboard.is_none());

    let mut app = answering(&[&["Yes", "No"]]);
    app.paste("");
    assert!(app.clipboard.is_none());
    assert_eq!(press(&mut app, Enter), answered(&app, vec![Choice(0)]));
    app.paste(" \r\n ");
    assert_eq!(app.draft(), "keep this draft \n ");
    assert!(app.clipboard.is_none());
    app.key(KeyEvent::new(Left, KeyModifiers::SHIFT));
    assert!(app.editor.is_selecting());
    app.paste("");
    assert!(app.clipboard.is_none());
    assert!(app.editor.is_selecting());
    app.editor.cancel_selection();
    ctrl(&mut app, 'r');
    app.paste("");
    assert!(app.clipboard.is_none());
    press(&mut app, Esc);
    app.update(Update::Append(Entry::Assistant("reply".into())));
    press(&mut app, BackTab);
    screen(&mut app, 60, 12);
    press(&mut app, Char('v'));
    assert!(app.scroll.selecting());
    app.paste("");
    assert!(app.clipboard.is_none());
    ctrl(&mut app, 'j');
    press(&mut app, Esc);
    app.paste("");
    assert!(app.clipboard.is_some());
    assert!(app.flash.is_none());
    assert_eq!(app.draft(), "keep this draft \n ");
    let mut other = demo().view;
    other.id = "another".into();
    app.update(Update::Reset(other));
    assert!(app.clipboard.is_none());
}

async fn complete_clipboard(app: &mut State, bytes: Vec<u8>) {
    let Some(Clipboard::Image { read, .. }) = &mut app.clipboard else {
        panic!()
    };
    *read = Box::pin(async move { Ok(bytes) });
    app.finish_clipboard().await;
}

#[tokio::test]
async fn clipboard_paste_keeps_returning_messages_separate() {
    let mut app = demo();
    ctrl(&mut app, 'v');
    app.update(Update::Unsent("earlier".into()));
    app.update(Update::Unsent("next".into()));
    assert!(app.draft().is_empty());
    complete_clipboard(&mut app, gif(0)).await;
    let Effect::Send(Action::Submit(prompt)) = press(&mut app, Enter) else {
        panic!()
    };
    assert!(prompt.text.is_empty());
    assert_eq!(
        prompt.images,
        [freehand_core::Attachment::new(gif(0)).unwrap()]
    );
    for text in ["earlier", "next"] {
        assert_eq!(app.draft(), text);
        assert!(app.images.is_empty());
        ctrl(&mut app, 'c');
    }
    app.paste("");
    app.update(Update::Prefill("/rejected".into()));
    assert!(app.draft().is_empty());
    complete_clipboard(&mut app, vec![]).await;
    assert_eq!(app.draft(), "/rejected");
    assert!(app.images.is_empty());
}

#[test]
fn full_draft_skips_clipboard_reads_until_an_image_is_removed() {
    let mut app = demo();
    for n in 0..8 {
        app.attach(gif(n)).unwrap();
    }
    app.paste("");
    ctrl(&mut app, 'v');
    assert!(app.clipboard.is_none());
    assert_eq!(app.images.len(), 8);
    assert!(screen(&mut app, 50, 10).contains("Attach up to 8 images"));
    press(&mut app, Backspace);
    app.paste("");
    assert!(app.clipboard.is_some());
}

#[test]
fn screenshots_stay_out_of_text_and_backspace_only_removes_the_last_at_the_start() {
    let mut app = demo();
    app.attach(gif(0)).unwrap();
    app.paste("[Image #1]x");
    app.attach(gif(255)).unwrap();
    press(&mut app, Backspace);
    let view = screen(&mut app, 40, 10);
    assert!(
        view.contains("[Image #1] [Image #2]\n › [Image #1]"),
        "{view}"
    );
    assert!(screen(&mut app, 20, 7).contains("[2 images]"));
    press(&mut app, Home);
    press(&mut app, Backspace);
    let Effect::Send(Action::Submit(prompt)) = press(&mut app, Enter) else {
        panic!()
    };
    assert_eq!(prompt.text, "[Image #1]");
    let first = freehand_core::Attachment::new(gif(0)).unwrap();
    assert_eq!(prompt.images, [first]);
    // History recalls exactly the typed text, never the screenshot.
    press(&mut app, Up);
    assert_eq!(
        press(&mut app, Enter),
        Effect::Send(Action::Submit("[Image #1]".into()))
    );
}

#[tokio::test]
async fn rewind_keeps_unpublished_drafts_and_their_attachments_in_order() {
    let mut app = demo();
    app.paste("/rewind 1");
    app.update(Update::Unsent("café".into()));
    app.update(Update::Unsent("next".into()));
    press(&mut app, Enter);
    assert_eq!(app.draft(), "café");
    ctrl(&mut app, 'v');
    app.update(Update::Rewound {
        view: demo().view,
        draft: "previous".into(),
    });
    app.update(Update::Notice("Rewound".into()));
    assert_eq!(app.update(Update::Quit), Effect::Quit);
    complete_clipboard(&mut app, gif(0)).await;
    assert!(screen(&mut app, 60, 12).contains("Rewound"));
    assert_eq!(app.draft(), "previous");
    assert!(app.images.is_empty());
    ctrl(&mut app, 'c');
    assert_eq!(app.draft(), "café");
    assert_eq!(
        app.images,
        [freehand_core::Attachment::new(gif(0)).unwrap()]
    );
    ctrl(&mut app, 'c');
    assert_eq!(app.draft(), "next");
    assert!(app.images.is_empty());
}

#[test]
fn rewind_preserves_edits_to_recalled_text_but_not_untouched_history() {
    for edited in [false, true] {
        let mut app = demo();
        app.paste("discarded");
        press(&mut app, Enter);
        app.paste("draft");
        press(&mut app, Up);
        assert_eq!(app.draft(), "discarded");
        if edited {
            app.paste(" 👩🏽‍💻");
        }
        app.update(Update::Rewound {
            view: demo().view,
            draft: "previous".into(),
        });
        ctrl(&mut app, 'c');
        if edited {
            assert_eq!(app.draft(), "discarded 👩🏽‍💻");
            ctrl(&mut app, 'c');
        }
        assert_eq!(app.draft(), "draft");
        ctrl(&mut app, 'c');
        assert!(app.draft().is_empty());
    }
}

#[test]
fn rewind_respects_drafts_and_cancel_and_forgets_discarded_input() {
    let mut app = demo();
    app.update(Update::Append(Entry::User {
        text: "previous".into(),
        images: 0,
        literal: false,
    }));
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
    assert_eq!(press(&mut app, Enter), Effect::None);
    assert!(screen(&mut app, 65, 15).contains("No matches"));
    press(&mut app, Esc);
    assert_eq!(app.draft(), "");
}

#[test]
fn recalled_file_mentions_pick_up_renames() {
    let mut app = demo();
    let tmp = tempfile::tempdir().unwrap();
    File::create(tmp.path().join("rust.md")).unwrap();
    app.view.cwd = tmp.path().display().to_string();
    for c in "read @ru".chars() {
        press(&mut app, Char(c));
    }
    assert_eq!(press(&mut app, Tab), Effect::None);
    assert_eq!(app.draft(), "read @rust.md ");

    // Editing a recalled mention doesn't type a new `@` to refresh the search.
    press(&mut app, Enter);
    fs::rename(tmp.path().join("rust.md"), tmp.path().join("rust.md.old")).unwrap();
    press(&mut app, Up);
    press(&mut app, Backspace);
    press(&mut app, Tab);
    assert_eq!(app.draft(), "read @rust.md.old ");
}

#[test]
fn file_mentions_rank_nested_filenames_and_respect_gitignore() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for dir in [
        "apps/website/src",
        "apps/backoffice/src",
        "apps/website/test",
        "generated",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
        File::create(root.join(dir).join("env.ts")).unwrap();
    }
    fs::create_dir(root.join("env.d")).unwrap();
    File::create(root.join("env.d/a")).unwrap();
    File::create(root.join("env.ts.bak")).unwrap();
    File::create(root.join("environment.ts")).unwrap();
    fs::write(root.join(".gitignore"), "generated/\n").unwrap();
    fs::write(root.join("apps/website/.gitignore"), "test/\n").unwrap();

    let mut app = demo();
    app.view.cwd = root.display().to_string();
    for c in "read @env.".chars() {
        press(&mut app, Char(c));
    }
    let menu = screen(&mut app, 80, 20);
    assert!(menu.find("@apps/website/src/env.ts").unwrap() < menu.find("@env.d/a").unwrap());

    press(&mut app, Char('t'));
    press(&mut app, Char('s'));
    let menu = screen(&mut app, 80, 20);
    assert!(menu.contains("@apps/website/src/env.ts"));
    assert!(menu.contains("@apps/backoffice/src/env.ts"));
    assert!(!menu.contains("generated/") && !menu.contains("website/test/"));
    assert!(!menu.contains("environment.ts"));
    press(&mut app, Tab);
    assert_eq!(app.draft(), "read @apps/website/src/env.ts ");
}

#[test]
fn fuzzy_directory_mentions_open_their_nonignored_children() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("apps/website/src")).unwrap();
    File::create(root.join("apps/website/private.ts")).unwrap();
    File::create(root.join("apps/website/example.ts")).unwrap();
    fs::write(root.join(".gitignore"), "*.ts\n!example.ts\n").unwrap();
    let mut app = demo();
    app.view.cwd = root.display().to_string();
    for c in "@WBST".chars() {
        press(&mut app, Char(c));
    }
    press(&mut app, Tab);
    assert_eq!(app.draft(), "@apps/website/");
    let menu = screen(&mut app, 80, 16);
    assert!(menu.contains("@apps/website/src/"));
    assert!(menu.contains("@apps/website/example.ts"));
    assert!(!menu.contains("private.ts"));
}

#[test]
fn discarded_text_clears_only_the_provisional_reply() {
    let mut app = demo();
    app.update(Update::Append(Entry::Assistant("Prior answer".into())));
    app.update(Update::Busy(true));
    app.update(Update::Delta("Cut off".into()));
    assert!(screen(&mut app, 72, 18).contains("Cut off"));
    app.update(Update::DiscardText);
    app.update(Update::Delta("Replacement".into()));
    let visible = screen(&mut app, 72, 18);
    assert!(visible.contains("Prior answer") && visible.contains("Replacement"));
    assert!(!visible.contains("Cut off"));
}

#[test]
fn activity_timer_shows_minutes_after_the_first_minute() {
    let mut app = demo();
    for (secs, expected) in [(59, "59s"), (60, "1m 00s"), (125, "2m 05s")] {
        app.busy = Some(std::time::Instant::now() - Duration::from_secs(secs));
        let visible = screen(&mut app, 36, 11);
        assert!(visible.contains(&format!("Working   {expected}")));
        assert!(visible.contains("Esc stop"));
    }
}

#[test]
fn narrow_bash_activity_keeps_the_timer_and_stop_hint_when_they_fit() {
    let mut app = demo();
    app.update(Update::ToolStart {
        command: "cargo check".into(),
        description: "Check workspace".into(),
        output: None,
    });
    app.busy = Some(std::time::Instant::now() - Duration::from_secs(125));
    assert!(screen(&mut app, 14, 11).contains("2m 05s"));
    for (width, secs, timer) in [
        (24, 125, "2m 05s"),
        (34, 125, "2m 05s"),
        (36, 600, "10m 00s"),
    ] {
        app.busy = Some(std::time::Instant::now() - Duration::from_secs(secs));
        let visible = screen(&mut app, width, 11);
        assert!(
            visible.contains("Running Bash") && visible.contains(timer),
            "{visible}"
        );
        if width >= 34 {
            assert!(visible.contains("Esc stop"), "{visible}");
        }
    }
    press(&mut app, BackTab);
    app.busy = Some(std::time::Instant::now() - Duration::from_secs(125));
    let output = screen(&mut app, 36, 11);
    assert!(
        output.contains("2m 05s") && output.contains("Ctrl-C stop"),
        "{output}"
    );
}

#[test]
fn tool_state_stream_interrupt_and_finish() {
    let mut app = demo();
    app.update(Update::Append(Entry::User {
        text: "Check the build".into(),
        images: 0,
        literal: false,
    }));
    app.update(Update::Busy(true));
    app.update(Update::Delta("Unfinished".into()));
    app.update(Update::Reconnect {
        attempt: 3,
        wait: Duration::from_secs(10),
    });
    let retry = screen(&mut app, 72, 16);
    assert!(retry.contains("Reconnecting in 10s · attempt 3"));
    assert!(!retry.contains("Unfinished"));
    assert!(screen(&mut app, 36, 11).contains("Esc stop"));
    assert_eq!(press(&mut app, Esc), Effect::Send(Action::Cancel));
    app.update(Update::Reconnected);
    for (width, height) in [(72, 16), (36, 11)] {
        let waiting = screen(&mut app, width, height);
        assert!(waiting.contains("Working") && !waiting.contains("Reconnecting"));
    }
    app.update(Update::Delta("Checking **Rust**".into()));
    let writing = screen(&mut app, 72, 16);
    assert!(writing.contains("Checking Rust") && !writing.contains("Reconnecting"));
    app.update(Update::Append(Entry::Assistant("Checking **Rust**".into())));
    let mut file = tempfile::NamedTempFile::new().unwrap();
    writeln!(file, "$ cargo check\nCompiling freehand").unwrap();
    app.update(Update::ToolStart {
        command: "cargo check".into(),
        description: "Check workspace".into(),
        output: Some(file.path().to_owned()),
    });
    let running = screen(&mut app, 72, 20);
    click(&mut app, &running, "Check workspace");
    app.tick();
    let snapshot = screen(&mut app, 72, 20);
    assert!(snapshot.contains("Compiling freehand"));
    assert_eq!(snapshot.matches("Checking Rust").count(), 1);
    assert_eq!(press(&mut app, Esc), Effect::Send(Action::Cancel));
    assert_eq!(ctrl(&mut app, 'c'), Effect::Send(Action::Cancel));
    click(&mut app, &snapshot, "Check workspace");
    app.update(Update::ToolEnd("Build failed\n[exit 1, 1.0s]".into()));
    app.update(Update::Busy(false));
    let snapshot = screen(&mut app, 72, 20);
    assert!(snapshot.contains("Build failed") && !snapshot.contains("Esc stop"));
    assert_eq!(ctrl(&mut app, 'd'), Effect::Send(Action::Quit));
}

#[test]
fn click_toggles_only_the_selected_tool_even_on_a_wrapped_description() {
    let mut app = demo();
    for (description, command, output) in [
        ("Find project root", "pwd", "/workshop"),
        (
            "Check the current branch in this repository",
            "git branch",
            "* main",
        ),
    ] {
        app.update(Update::Append(Entry::Tool {
            command: command.into(),
            description: description.into(),
            result: format!("{output}\n[exit 0]"),
        }));
    }
    let folded = screen(&mut app, 30, 20);
    click(&mut app, &folded, "repository");
    let one = screen(&mut app, 30, 20);
    assert!(
        one.contains("git branch") && one.contains("* main"),
        "{one}"
    );
    assert!(!one.contains("/workshop"));
    click(&mut app, &one, "* main");
    let focused = screen(&mut app, 30, 20);
    assert!(focused.contains("* main") && !focused.contains("/workshop"));
    assert_eq!(keys(&mut app, "Vy"), Effect::Copy("* main".into()));
    click(&mut app, &focused, "project root");
    let both = screen(&mut app, 72, 20);
    assert!(both.contains("/workshop") && both.contains("* main"));
    click(&mut app, &both, "repository");
    let first = screen(&mut app, 72, 20);
    assert!(first.contains("/workshop") && !first.contains("* main"));
    // A stray Ctrl-O must leave the mixed fold state alone in either pane.
    ctrl(&mut app, 'o');
    assert_eq!(screen(&mut app, 72, 20), first);
    press(&mut app, BackTab);
    let output = screen(&mut app, 72, 20);
    ctrl(&mut app, 'o');
    assert_eq!(screen(&mut app, 72, 20), output);
}

#[test]
fn tab_and_enter_toggle_only_the_tool_title_under_the_output_cursor() {
    let mut app = demo();
    for (description, result) in [
        ("First tool", "unrelated"),
        ("Check the current branch in this repository", "main"),
    ] {
        app.update(Update::Append(Entry::Tool {
            command: "git branch".into(),
            description: description.into(),
            result: format!("{result}\n[exit 0]"),
        }));
    }
    press(&mut app, BackTab);
    // Initial focus is the last wrapped row of the second title.
    let folded = screen(&mut app, 30, 20);
    press(&mut app, Tab);
    let open = screen(&mut app, 30, 20);
    assert!(
        open.contains("│ main") && !open.contains("unrelated"),
        "{open}"
    );
    press(&mut app, Enter);
    assert_eq!(screen(&mut app, 30, 20), folded);

    keys(&mut app, "V");
    press(&mut app, Enter);
    let selecting = screen(&mut app, 30, 20);
    assert!(selecting.contains("VISUAL LINE") && !selecting.contains("│ main"));
    press(&mut app, Esc);
    press(&mut app, Enter);
    screen(&mut app, 30, 20);
    keys(&mut app, "jj"); // Move past the command onto its result.
    screen(&mut app, 30, 20);
    press(&mut app, Tab);
    assert_eq!(keys(&mut app, "yy"), Effect::Copy("main".into()));
    assert!(screen(&mut app, 30, 20).contains("│ main"));
}

#[test]
fn toggling_a_long_result_near_the_bottom_keeps_the_title_in_place() {
    let mut app = demo();
    app.update(Update::Append(Entry::Notice("earlier\n".repeat(10))));
    app.update(Update::Append(Entry::Tool {
        command: "seq 50".into(),
        description: "List numbers".into(),
        result: (1..=50).map(|n| format!("{n}\n")).collect::<String>() + "[exit 0]",
    }));
    let folded = screen(&mut app, 48, 14);
    let row = click(&mut app, &folded, "▸ List numbers");
    let open = screen(&mut app, 48, 14);
    assert!(
        open.lines().nth(row).unwrap().contains("▾ List numbers"),
        "{open}"
    );

    app.mouse(mouse(MouseEventKind::ScrollDown, 3));
    assert!(screen(&mut app, 48, 14).contains("│ 1"));
    app.mouse(mouse(MouseEventKind::ScrollUp, 3));
    let back = screen(&mut app, 48, 14);
    click(&mut app, &back, "List numbers");
    assert_eq!(screen(&mut app, 48, 14), folded);
}

#[test]
fn clicked_live_call_keeps_its_output_open_on_completion() {
    let mut app = demo();
    let mut log = tempfile::NamedTempFile::new().unwrap();
    writeln!(log, "$ make\nbuilding").unwrap();
    app.update(Update::ToolStart {
        command: "make".into(),
        description: "Compile project".into(),
        output: Some(log.path().to_owned()),
    });
    let running = screen(&mut app, 60, 14);
    click(&mut app, &running, "Compile project");
    app.tick();
    assert!(screen(&mut app, 60, 14).contains("building"));
    app.update(Update::ToolEnd("built\n[exit 0]".into()));
    assert!(screen(&mut app, 60, 14).contains("built"));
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
    assert!(!app.mouse(mouse(Moved, 2)));
    assert!(!app.mouse(mouse(ScrollDown, 2)));
    assert!(app.mouse(mouse(ScrollUp, 2)));
    let before = screen(&mut app, 60, 12);
    app.update(Update::Delta("\n\nsixth".into()));
    let after = screen(&mut app, 60, 12);
    assert!(before.lines().take(7).eq(after.lines().take(7)));
    assert!(!after.contains("sixth"));
    assert!(app.mouse(mouse(ScrollDown, 2)));
    assert!(app.mouse(mouse(ScrollDown, 2)));
    assert!(!app.mouse(mouse(ScrollDown, 2)));
    app.update(Update::Delta("\n\nseventh".into()));
    assert!(screen(&mut app, 60, 12).contains("seventh"));
}

#[test]
fn focused_output_follows_streaming_only_from_the_last_screen_row() {
    let mut app = demo();
    app.update(Update::Busy(true));
    app.update(Update::Append(Entry::User {
        text: "question".into(),
        images: 0,
        literal: false,
    }));
    press(&mut app, BackTab);
    screen(&mut app, 30, 10);

    app.update(Update::Delta("one\n\ntwo\n\nthree\n\nfour".into()));
    let latest = screen(&mut app, 30, 10);
    assert!(latest.contains("four"), "{latest}");
    assert_eq!(keys(&mut app, "yy"), Effect::Copy("four".into()));

    app.update(Update::Delta(" words that fill the row wrapped".into()));
    let wrapped = screen(&mut app, 30, 10);
    assert!(wrapped.contains("row\n wrapped"), "{wrapped}");
    press(&mut app, Up); // Same logical line, but no longer on the last screen row.
    app.update(Update::Delta("\n\nfive\n\nsix".into()));
    let paused = screen(&mut app, 30, 10);
    assert!(
        paused.contains("four") && !paused.contains("six"),
        "{paused}"
    );
    assert_eq!(
        keys(&mut app, "yy"),
        Effect::Copy("four words that fill the row wrapped".into())
    );

    press(&mut app, End);
    app.update(Update::Delta("\n\nseven\n\neight".into()));
    let resumed = screen(&mut app, 30, 10);
    assert!(resumed.contains("eight"), "{resumed}");
    assert_eq!(keys(&mut app, "yy"), Effect::Copy("eight".into()));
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
fn rejected_command_waits_behind_a_newer_draft() {
    let mut app = demo();
    app.paste("new draft");
    app.attach(gif(0)).unwrap();
    app.update(Update::Prefill("/check before".into()));
    assert_eq!(app.draft(), "new draft");
    assert!(screen(&mut app, 80, 24).contains("[Image #1]"));
    ctrl(&mut app, 'c');
    assert_eq!(app.draft(), "/check before");
    assert!(!screen(&mut app, 80, 24).contains("[Image #1]"));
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
    click(&mut app, &folded, "Locate project");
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
    app.update(Update::Append(Entry::Tool {
        command: "ls".into(),
        description: "List files".into(),
        result: "example.txt\n[exit 0]".into(),
    }));
    app.update(Update::ToolStart {
        command: "pwd".into(),
        description: "Private shell".into(),
        output: None,
    });
    app.update(Update::ToolEnd("/tmp/example\n[exit 0, 0.1s]".into()));
    let snapshot = screen(&mut app, 80, 24);
    assert!(snapshot.contains("/tmp/example") && !snapshot.contains("example.txt"));
}

fn keys(app: &mut State, text: &str) -> Effect {
    let mut effect = Effect::None;
    for c in text.chars() {
        assert_eq!(effect, Effect::None);
        effect = press(app, Char(c));
    }
    effect
}

#[test]
fn output_focus_preserves_the_draft_and_styled_view_and_returns_to_the_saved_position() {
    let mut app = demo();
    app.update(Update::Append(Entry::Assistant(
        "# Heading\n\nUse **these** `words`.".into(),
    )));
    app.paste("pending");
    press(&mut app, Left);
    let mut tty = Terminal::new(TestBackend::new(56, 15)).unwrap();
    tty.draw(|f| app.render(f)).unwrap();
    let before = tty.backend().buffer().clone();
    let draft = tty.get_cursor_position().unwrap();
    press(&mut app, BackTab);
    tty.draw(|f| app.render(f)).unwrap();
    let start = tty.get_cursor_position().unwrap();
    assert_eq!(before[start].symbol(), "U");
    for y in 1..10 {
        for x in 0..56 {
            assert_eq!(before[(x, y)], tty.backend().buffer()[(x, y)]);
        }
    }
    app.paste("ignored");
    assert_eq!(press(&mut app, Enter), Effect::None);
    keys(&mut app, "wv");
    tty.draw(|f| app.render(f)).unwrap();
    let pos = tty.get_cursor_position().unwrap();
    let cell = &tty.backend().buffer()[pos];
    assert_eq!(cell.symbol(), "t");
    assert!(
        cell.modifier
            .contains(ratatui::style::Modifier::BOLD | ratatui::style::Modifier::REVERSED)
    );
    press(&mut app, Esc);
    press(&mut app, Char('i'));
    tty.draw(|f| app.render(f)).unwrap();
    assert_eq!(tty.get_cursor_position().unwrap(), draft);
    assert_eq!(app.draft(), "pending");
    press(&mut app, BackTab);
    tty.draw(|f| app.render(f)).unwrap();
    assert_eq!(tty.get_cursor_position().unwrap(), pos);
    assert_eq!(keys(&mut app, "v$y"), Effect::Copy("these words.".into()));
}

#[test]
fn clicking_scrolled_output_targets_the_painted_character_and_preserves_the_draft() {
    let mut app = demo();
    app.update(Update::Append(Entry::Notice(
        "offscreen\nabove\nabc界def\nbelow\nlast".into(),
    )));
    app.paste("draft");
    press(&mut app, Left);
    let view = screen(&mut app, 56, 10);
    // Column 6 is the second cell of 界, not the start of the next character.
    let row = click(&mut app, &view, "abc界");
    let mut tty = Terminal::new(TestBackend::new(56, 10)).unwrap();
    tty.draw(|f| app.render(f)).unwrap();
    let pos = tty.get_cursor_position().unwrap();
    assert_eq!(usize::from(pos.y), row);
    assert_eq!(tty.backend().buffer()[pos].symbol(), "界");
    assert_eq!(keys(&mut app, "v$y"), Effect::Copy("界def".into()));
    click(&mut app, &view, "draft");
    press(&mut app, Char('!'));
    assert_eq!(app.draft(), "draf!t");
}

#[test]
fn dragging_backwards_across_wrapped_output_leaves_a_keyboard_selection() {
    use MouseButton::Left;
    use MouseEventKind::{Down, Drag, Up};
    let mut app = demo();
    app.update(Update::Append(Entry::Shell {
        command: "cat".into(),
        description: String::new(),
        result: "abcdefghij klmn\nopqrs".into(),
    }));
    let view = screen(&mut app, 14, 12);
    assert!(view.contains("│ abcdefghij\n klmn\n │ opqrs"), "{view}");
    app.mouse(mouse(Down(Left), 4)); // r
    screen(&mut app, 14, 12);
    app.mouse(MouseEvent {
        column: 12,
        ..mouse(Drag(Left), 2)
    }); // j
    app.mouse(MouseEvent {
        column: 12,
        ..mouse(Up(Left), 2)
    });
    assert!(screen(&mut app, 14, 12).contains("VISUAL"));
    assert_eq!(keys(&mut app, "hy"), Effect::Copy("ij klmn\nopqr".into()));
}

#[test]
fn drag_includes_the_release_glyph_across_soft_wraps_and_resize() {
    use MouseButton::Left;
    use MouseEventKind::{Down, Drag, Up};
    use ratatui::style::Modifier;
    let mut app = demo();
    app.update(Update::Append(Entry::Notice(
        "1234567界e\u{301}👩‍💻語!".into(),
    )));
    app.paste("draft");
    let mut tty = Terminal::new(TestBackend::new(14, 12)).unwrap();
    let point = |kind, column, row| MouseEvent {
        column,
        ..mouse(kind, row)
    };
    for reverse in [false, true] {
        tty.backend_mut().resize(14, 12);
        tty.draw(|f| app.render(f)).unwrap();
        // Both endpoints are the trailing cell of a double-width character.
        let (from, to) = if reverse {
            ((2, 2), (9, 1))
        } else {
            ((9, 1), (2, 2))
        };
        app.mouse(point(Down(Left), from.0, from.1));
        tty.draw(|f| app.render(f)).unwrap();
        if !reverse {
            app.mouse(point(Drag(Left), 10, 1)); // e + combining accent
            tty.draw(|f| app.render(f)).unwrap();
        }
        // A fast drag can arrive as just a press and a release.
        app.mouse(point(Up(Left), to.0, to.1));
        tty.draw(|f| app.render(f)).unwrap();
        let pos = tty.get_cursor_position().unwrap();
        assert_eq!((pos.x, pos.y), (to.0 - 1, to.1));
        tty.backend_mut().resize(60, 12);
        tty.draw(|f| app.render(f)).unwrap();
        let buf = tty.backend().buffer();
        for (col, glyph) in [
            (9, "界"),
            (11, "e\u{301}"),
            (12, "👩‍💻"),
            (14, "語"),
            (16, "!"),
        ] {
            let cell = &buf[(col, 1)];
            assert_eq!(cell.symbol(), glyph);
            assert_eq!(cell.modifier.contains(Modifier::REVERSED), glyph != "!");
        }
        assert_eq!(keys(&mut app, "y"), Effect::Copy("界e\u{301}👩‍💻語".into()));
    }
    assert_eq!(app.draft(), "draft");
}

#[test]
fn moving_the_draft_caret_keeps_graphemes_and_following_cells_intact() {
    for glyph in ["e\u{301}", "👩‍💻", "👍🏻", "✈️", "🇯🇵"] {
        let mut app = demo();
        let text = format!("abcdefghij\n界{glyph}X");
        app.paste(&text);
        let mut tty = Terminal::new(TestBackend::new(14, 10)).unwrap();
        press(&mut app, Left);
        for expected in [5 + crate::output::width(glyph) as u16, 5] {
            tty.draw(|f| app.render(f)).unwrap();
            let pos = tty.get_cursor_position().unwrap();
            let buf = tty.backend().buffer();
            let at_x = 5 + crate::output::width(glyph) as u16;
            assert_eq!(buf[(5, pos.y)].symbol(), glyph);
            assert_eq!(buf[(at_x, pos.y)].symbol(), "X");
            assert_eq!(pos.x, expected, "{glyph}");
            press(&mut app, Left);
        }
        assert_eq!(app.draft(), text);
    }
}

#[test]
fn draft_selection_replacement_and_deletion_use_the_same_graphemes() {
    let shift = |key| KeyEvent::new(key, KeyModifiers::SHIFT);
    for glyph in ["e\u{301}", "👩‍💻", "👍🏻", "✈️", "🇯🇵", "👨‍👩‍👧‍👦"]
    {
        let text = format!("ab\t{glyph}X");
        let mut app = demo();
        app.paste(&text);
        press(&mut app, Left);
        app.key(shift(Left));
        let mut tty = Terminal::new(TestBackend::new(24, 10)).unwrap();
        tty.draw(|f| app.render(f)).unwrap();
        let pos = tty.get_cursor_position().unwrap();
        let cell = &tty.backend().buffer()[pos];
        assert_eq!(cell.symbol(), glyph);
        assert_eq!(Some(cell.bg), app.editor.selection_style().bg);
        press(&mut app, Char('z'));
        assert_eq!(app.draft(), "ab\tzX");

        for delete in [Backspace, Delete] {
            app.replace_text(&text);
            press(&mut app, Left);
            app.key(shift(Left));
            app.key(shift(Right)); // Collapse the selection before deleting.
            if delete == Delete {
                press(&mut app, Left);
            }
            press(&mut app, delete);
            assert_eq!(app.draft(), "ab\tX");
            assert!(app.editor.undo());
            assert_eq!(app.draft(), text);
        }
    }
}

#[test]
fn draft_edits_preserve_trailing_marks_and_the_following_line() {
    for len in [1, 65536] {
        // TextArea's absolute jump only accepts u16 coordinates.
        let prefix = "a".repeat(len);
        let mut app = demo();
        app.paste(&format!("{prefix}e\u{301}\nX"));
        for _ in 0..3 {
            press(&mut app, Left);
        }
        assert_eq!(app.editor.cursor(), (0, len));
        press(&mut app, Delete);
        assert_eq!(app.draft(), format!("{prefix}\nX"));
    }
}

#[test]
fn narrow_draft_keeps_wrapped_emoji_and_the_following_character_visible() {
    for text in [
        "111111👩‍💻X",
        "11111111✈️X",
        "✈️\t✈️\tX",
        "✈️✈️✈️✈️✈️✈️X",
        "11👨‍👩‍👧‍👦X",
    ] {
        let mut app = demo();
        app.paste(text);
        press(&mut app, Left);
        let mut tty = Terminal::new(TestBackend::new(24, 15)).unwrap();
        for width in [24, 14, 15, 24] {
            tty.backend_mut().resize(width, 15);
            tty.draw(|f| app.render(f)).unwrap();
            let pos = tty.get_cursor_position().unwrap();
            let buf = tty.backend().buffer();
            assert_eq!(buf[pos].symbol(), "X", "{text:?} width={width}");
            let visible = buf
                .content()
                .iter()
                .map(|cell| cell.symbol().trim())
                .collect::<String>();
            assert!(
                visible.contains(&text.replace('\t', "")),
                "{text:?} width={width}"
            );
        }
    }
}

#[test]
fn yanks_keep_real_line_breaks_and_ignore_wraps_and_tool_gutters() {
    let mut app = demo();
    app.update(Update::Append(Entry::User {
        text: "question".into(),
        images: 0,
        literal: false,
    }));
    let command = "cargo build --release --target x86_64-unknown-linux-gnu";
    app.update(Update::Append(Entry::Shell {
        description: String::new(),
        command: command.into(),
        result: "  first\nsecond".into(),
    }));
    press(&mut app, BackTab);
    screen(&mut app, 22, 11);
    assert_eq!(keys(&mut app, "kkVy"), Effect::Copy(command.into()));
    keys(&mut app, "V");
    screen(&mut app, 80, 12);
    assert_eq!(
        keys(&mut app, "jjy"),
        Effect::Copy(format!("{command}\n  first\nsecond"))
    );
    assert_eq!(
        keys(&mut app, "Gvggy"),
        Effect::Copy(format!("question\n\n{command}\n  first\nsecond"))
    );
    assert_eq!(
        keys(&mut app, "vGy"),
        Effect::Copy(format!("question\n\n{command}\n  first\nsecond"))
    );
}

#[test]
fn character_motion_respects_graphemes_word_ends_and_escaped_quotes() {
    let mut app = demo();
    app.update(Update::Append(Entry::Notice(
        "界👩‍💻e\u{301} one two three four\nouter(inner(value))\nuse \"a \\\"quoted\\\" value\""
            .into(),
    )));
    press(&mut app, BackTab);
    screen(&mut app, 50, 14);
    assert_eq!(
        keys(&mut app, "ggvlly"),
        Effect::Copy("界👩‍💻e\u{301}".into())
    );
    assert_eq!(
        keys(&mut app, "lllveeeey"),
        Effect::Copy(" one two three four".into())
    );
    assert_eq!(
        keys(&mut app, "Gk0wvi(y"),
        Effect::Copy("inner(value)".into())
    );
    assert_eq!(
        keys(&mut app, "Gbvi\"y"),
        Effect::Copy(r#"a \"quoted\" value"#.into())
    );
}

#[test]
fn visual_selection_survives_stream_reformatting_and_commit() {
    let mut app = demo();
    app.update(Update::Busy(true));
    app.update(Update::Delta("First\n\n**partial".into()));
    press(&mut app, BackTab);
    screen(&mut app, 44, 12);
    // A delta can arrive between the last paint and the Visual keystroke.
    app.update(Update::Delta("**".into()));
    keys(&mut app, "V");
    app.update(Update::Delta("\n\nMore".into()));
    assert!(screen(&mut app, 44, 12).contains("**partial"));
    app.update(Update::Append(Entry::Assistant(
        "First\n\n**partial**\n\nMore".into(),
    )));
    assert!(!screen(&mut app, 44, 12).contains("More"));
    assert_eq!(press(&mut app, Char('y')), Effect::Copy("**partial".into()));
    let latest = screen(&mut app, 44, 12);
    assert!(latest.contains("More") && latest.contains("NORMAL"));
    assert_eq!(keys(&mut app, "Gyy"), Effect::Copy("More".into()));
    keys(&mut app, "v");
    assert_eq!(press(&mut app, Esc), Effect::None);
    assert_eq!(ctrl(&mut app, 'c'), Effect::Send(Action::Cancel));
}

#[test]
fn completing_a_tool_does_not_fold_an_active_selection() {
    let mut app = demo();
    app.update(Update::ToolStart {
        command: "cargo check".into(),
        description: "Check project".into(),
        output: Some("log".into()),
    });
    screen(&mut app, 50, 14);
    assert!(app.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 1)));
    press(&mut app, BackTab);
    screen(&mut app, 50, 14);
    keys(&mut app, "V");
    app.update(Update::ToolEnd("done\n[exit 0]".into()));
    assert!(screen(&mut app, 50, 14).contains("cargo check"));
    assert_eq!(keys(&mut app, "y"), Effect::Copy("cargo check".into()));
}

#[test]
fn output_starts_on_the_last_visible_row_not_the_end_of_scrollback() {
    let mut app = demo();
    app.update(Update::Append(Entry::Notice(
        (0..50).map(|i| format!("row {i}\n")).collect(),
    )));
    screen(&mut app, 26, 13);
    press(&mut app, PageUp);
    let scrolled = screen(&mut app, 26, 13);
    let last = scrolled
        .lines()
        .rfind(|line| line.contains("row "))
        .unwrap()
        .trim();
    assert_ne!(last, "row 49");
    press(&mut app, BackTab);
    let focused = screen(&mut app, 26, 13);
    assert!(focused.contains("i input"));
    assert_eq!(keys(&mut app, "v$y"), Effect::Copy(last.into()));
    keys(&mut app, "ggV");
    screen(&mut app, 26, 13);
    ctrl(&mut app, 'd');
    assert!(!screen(&mut app, 26, 13).contains("row 0\n"));
    ctrl(&mut app, 'u');
    assert_eq!(keys(&mut app, "y"), Effect::Copy("row 0".into()));
}

#[test]
fn prompt_rule_spans_padding_and_wrapped_text_without_affecting_selection() {
    for theme in ["dark", "light"] {
        let mut app = demo();
        app.view.theme = theme.into();
        let text = "one two three four five six\nnext";
        app.update(Update::Append(Entry::User {
            text: text.into(),
            images: 0,
            literal: false,
        }));
        app.update(Update::Append(Entry::Assistant("reply".into())));
        let mut tty = Terminal::new(TestBackend::new(30, 14)).unwrap();
        tty.draw(|f| app.render(f)).unwrap();
        let buf = tty.backend().buffer();
        let tint = buf[(3, 2)].bg;
        assert_ne!(buf[(3, 6)].bg, tint); // Spacer
        assert_ne!(buf[(3, 7)].bg, tint); // Reply
        for (y, first) in [(1, " "), (2, "o"), (3, "s"), (4, "n"), (5, " ")] {
            assert_eq!(buf[(1, y)].symbol(), "▍");
            assert_eq!(buf[(1, y)].fg, buf[(1, 0)].fg); // Freehand violet
            assert_eq!(buf[(3, y)].symbol(), first);
            assert_eq!(buf[(3, y)].bg, tint);
            assert_eq!(buf[(28, y)].bg, tint);
        }

        // Click the second character on a soft wrap and resize mid-selection.
        app.mouse(MouseEvent {
            column: 4,
            ..mouse(MouseEventKind::Down(MouseButton::Left), 3)
        });
        tty.draw(|f| app.render(f)).unwrap();
        let pos = tty.get_cursor_position().unwrap();
        assert_eq!(tty.backend().buffer()[pos].symbol(), "i");
        keys(&mut app, "Vj");
        tty.backend_mut().resize(18, 14);
        tty.draw(|f| app.render(f)).unwrap();
        assert_eq!(keys(&mut app, "y"), Effect::Copy(text.into()));
    }
}

#[test]
fn prompt_padding_never_hides_the_last_line_or_traps_the_output_cursor() {
    let mut app = demo();
    app.update(Update::Append(Entry::User {
        text: "one\ntwo".into(),
        images: 0,
        literal: false,
    }));
    for height in [7, 8, 9] {
        let view = screen(&mut app, 30, height);
        assert!(view.contains("▍ two"), "{view}");
    }

    app.update(Update::Append(Entry::Assistant("reply".into())));
    press(&mut app, BackTab);
    screen(&mut app, 30, 16);
    // Only the existing message separator is a stop between prompt and reply.
    assert_eq!(keys(&mut app, "kkyy"), Effect::Copy("two".into()));
    assert_eq!(keys(&mut app, "jjyy"), Effect::Copy("reply".into()));
    assert_eq!(
        keys(&mut app, "ggVGy"),
        Effect::Copy("one\ntwo\n\nreply".into())
    );
}

#[test]
fn dragging_across_prompt_padding_copies_only_the_prompt_in_either_direction() {
    let text = "hello\nworld 👩‍💻";
    for (from, to) in [(1, 4), (4, 1)] {
        let mut app = demo();
        app.update(Update::Append(Entry::User {
            text: text.into(),
            images: 0,
            literal: false,
        }));
        app.update(Update::Append(Entry::Assistant("reply".into())));
        screen(&mut app, 30, 15);
        app.mouse(mouse(MouseEventKind::Down(MouseButton::Left), from));
        screen(&mut app, 30, 15);
        app.mouse(mouse(MouseEventKind::Up(MouseButton::Left), to));
        screen(&mut app, 30, 15);
        assert_eq!(keys(&mut app, "y"), Effect::Copy(text.into()));
    }
}

#[test]
fn clicking_bottom_padding_keeps_the_cursor_visible_and_follows_the_reply() {
    let mut app = demo();
    app.update(Update::Append(Entry::User {
        text: "hello".into(),
        images: 0,
        literal: false,
    }));
    app.update(Update::Busy(true));
    let mut tty = Terminal::new(TestBackend::new(30, 8)).unwrap();
    tty.draw(|f| app.render(f)).unwrap();
    // Just the prompt text and its bottom padding fit.
    app.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2));
    tty.draw(|f| app.render(f)).unwrap();
    assert!(tty.backend().cursor_visible());
    let pos = tty.get_cursor_position().unwrap();
    assert_eq!(tty.backend().buffer()[pos].symbol(), "o");
    app.update(Update::Delta("one\n\ntwo\n\nthree".into()));
    let view = screen(&mut app, 30, 8);
    assert!(view.contains("three"), "{view}");
}

#[test]
fn find_prioritizes_prompt_text_over_padding_and_attachments_in_short_panes() {
    for (images, width, height) in [(0, 30, 7), (1, 30, 7), (1, 30, 8), (1, 30, 9), (10, 14, 7)] {
        let mut app = demo();
        app.update(Update::Append(Entry::User {
            text: "needle".into(),
            images,
            literal: false,
        }));
        app.update(Update::Append(Entry::Assistant("reply".into())));
        screen(&mut app, width, height);
        ctrl(&mut app, 'f');
        keys(&mut app, "needle");
        press(&mut app, Enter);
        let view = screen(&mut app, width, height);
        assert!(view.contains("▍ needle"), "{view}");
        if height >= 8 {
            assert!(view.contains("▍ [Image #1]"), "{view}");
        }
        if height == 9 {
            assert_eq!(view.lines().nth(1), Some(" ▍"));
        }
    }
}

#[test]
fn image_only_prompt_fits_on_one_row_in_the_smallest_pane() {
    let mut app = demo();
    app.update(Update::Append(Entry::User {
        text: String::new(),
        images: 1,
        literal: false,
    }));
    app.update(Update::Append(Entry::Assistant("reply".into())));
    let view = screen(&mut app, 14, 12);
    assert!(view.contains("▍\n ▍ [Image #1]\n ▍\n\n reply"), "{view}");
}

#[test]
fn output_brackets_jump_between_user_prompts_without_wrapping() {
    let mut app = demo();
    app.update(Update::Append(Entry::User {
        text: "First [topic]".into(),
        images: 0,
        literal: false,
    }));
    app.update(Update::Append(Entry::Assistant(
        "long reply\n\n".repeat(20),
    )));
    app.update(Update::Append(Entry::Notice("› not a prompt".into())));
    app.update(Update::Append(Entry::User {
        text: "Second\nmore detail".into(),
        images: 0,
        literal: false,
    }));
    app.update(Update::Append(Entry::Assistant(
        "latest reply\n\n".repeat(20),
    )));
    ctrl(&mut app, 'k');
    screen(&mut app, 36, 14);

    keys(&mut app, "[");
    assert!(screen(&mut app, 36, 14).contains("▍ Second"));
    // Even from the second line of a prompt, [ moves to the previous message.
    assert_eq!(keys(&mut app, "j[yy"), Effect::Copy("First [topic]".into()));
    assert!(screen(&mut app, 36, 14).contains("▍ First [topic]"));
    assert_eq!(keys(&mut app, "[wvi[y"), Effect::Copy("topic".into()));

    keys(&mut app, "]");
    let jumped = screen(&mut app, 36, 14);
    assert!(
        jumped.contains("▍ Second") && jumped.contains("latest reply"),
        "{jumped}"
    );
    assert_eq!(keys(&mut app, "]v$y"), Effect::Copy("Second".into()));
}

#[test]
fn output_line_yanks_keep_code_and_shell_tabs_but_not_gutters() {
    let mut app = demo();
    let recipe = "\tcargo build\t--locked";
    app.update(Update::Append(Entry::Assistant(format!(
        "```make\nbuild:\n{recipe}\n```"
    ))));
    app.update(Update::Append(Entry::Shell {
        description: String::new(),
        command: "cat Makefile".into(),
        result: recipe.into(),
    }));
    press(&mut app, BackTab);
    screen(&mut app, 18, 17);
    keys(&mut app, "ggj");
    assert_eq!(keys(&mut app, "jyy"), Effect::Copy(recipe.into()));
    // Tabs are not painted, so the first selectable cell is the c of cargo.
    assert_eq!(keys(&mut app, "vy"), Effect::Copy("c".into()));
    assert_eq!(keys(&mut app, "GVy"), Effect::Copy(recipe.into()));
}

#[test]
fn output_empty_line_yanks_a_newline() {
    let mut app = demo();
    app.update(Update::Append(Entry::Notice("one\n\nthree\n\n".into())));
    press(&mut app, BackTab);
    screen(&mut app, 28, 12);
    assert_eq!(keys(&mut app, "kyy"), Effect::Copy("\n".into()));
    assert_eq!(keys(&mut app, "Vy"), Effect::Copy("\n".into()));
    // A final blank line is still selectable, unlike the spacer after a message.
    app.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 4));
    screen(&mut app, 28, 12);
    assert_eq!(keys(&mut app, "yy"), Effect::Copy("\n".into()));
}

#[test]
fn output_cursor_skips_consumed_wrap_spaces_but_a_range_keeps_them() {
    let mut app = demo();
    // The first line's trailing tab must not create a phantom display row.
    app.update(Update::Append(Entry::Notice(
        "123456789012 \t\nabcdefghijkl mnop".into(),
    )));
    press(&mut app, BackTab);
    let mut tty = Terminal::new(TestBackend::new(14, 12)).unwrap();
    tty.draw(|f| app.render(f)).unwrap();
    keys(&mut app, "hv");
    tty.draw(|f| app.render(f)).unwrap();
    let position = tty.get_cursor_position().unwrap();
    let cell = &tty.backend().buffer()[position];
    assert_eq!(cell.symbol(), "l");
    assert!(cell.modifier.contains(ratatui::style::Modifier::REVERSED));
    assert_eq!(keys(&mut app, "y"), Effect::Copy("l".into()));
    assert_eq!(keys(&mut app, "vly"), Effect::Copy("l m".into()));
}

#[test]
fn output_cursor_stays_in_its_message_after_tool_folds_and_focus_changes() {
    let mut app = demo();
    app.update(Update::Append(Entry::Tool {
        command: "cat hello".into(),
        description: "Show greeting".into(),
        result: "hello\n[exit 0]".into(),
    }));
    app.update(Update::Append(Entry::Assistant(
        "This is the answer".into(),
    )));
    ctrl(&mut app, 'k');
    screen(&mut app, 50, 16);
    keys(&mut app, "w");
    let folded = screen(&mut app, 50, 16);
    click(&mut app, &folded, "Show greeting");
    let open = screen(&mut app, 50, 16);
    assert!(open.contains("cat hello"));
    assert_eq!(keys(&mut app, "v$y"), Effect::Copy("is the answer".into()));
    ctrl(&mut app, 'j');
    click(&mut app, &open, "Show greeting");
    app.update(Update::Append(Entry::Notice("later".into())));
    screen(&mut app, 32, 16);
    ctrl(&mut app, 'k');
    screen(&mut app, 32, 16);
    assert_eq!(keys(&mut app, "v$y"), Effect::Copy("is the answer".into()));
    assert_eq!(keys(&mut app, "Gyy"), Effect::Copy("later".into()));
}

#[test]
fn output_selection_below_a_reflowing_table_survives_resize_and_release() {
    let mut app = demo();
    app.update(Update::Append(Entry::Assistant(
        "| Name | Value |\n| --- | --- |\n| Test | This cell spans multiple lines when the terminal narrows |\n\nSome text here".into(),
    )));
    press(&mut app, BackTab);
    screen(&mut app, 80, 18);
    keys(&mut app, "wve");
    screen(&mut app, 30, 18);
    assert_eq!(keys(&mut app, "y"), Effect::Copy("text".into()));
    screen(&mut app, 30, 18);
    assert_eq!(keys(&mut app, "v$y"), Effect::Copy("text here".into()));
    screen(&mut app, 80, 18);
    assert_eq!(keys(&mut app, "yy"), Effect::Copy("Some text here".into()));
}

#[test]
fn gx_follows_a_styled_markdown_label_and_its_wrapped_destination() {
    let mut app = demo();
    let url = "https://example.org/doc_(v2)/guide?lang=文#intro";
    app.update(Update::Append(Entry::Assistant(format!(
        "[**Read** more]({url}) · [Other](https://example.org/other)"
    ))));
    ctrl(&mut app, 'k');
    screen(&mut app, 90, 14);
    let expected = Effect::OpenLink(Some(url.parse().unwrap()));
    assert_eq!(keys(&mut app, "gggx"), expected);
    assert_eq!(keys(&mut app, "wgx"), expected);
    screen(&mut app, 23, 14);
    assert_eq!(keys(&mut app, "0jjgx"), expected);
    assert_eq!(
        keys(&mut app, "Ghgx"),
        Effect::OpenLink(Some("https://example.org/other".parse().unwrap()))
    );
    assert_eq!(keys(&mut app, "vgx"), Effect::None);
    assert_eq!(keys(&mut app, "y"), Effect::Copy("r".into()));
}

#[test]
fn gx_only_opens_web_links_at_the_cursor() {
    let mut app = demo();
    app.update(Update::Append(Entry::Assistant(
        "[local](file:///tmp/example) [run](javascript:alert(1))".into(),
    )));
    app.update(Update::Append(Entry::Notice(
        "ftp://example.org/docs\nSee (https://example.org/wiki/Rust_(language)).".into(),
    )));
    ctrl(&mut app, 'k');
    screen(&mut app, 90, 15);
    assert_eq!(keys(&mut app, "gggx"), Effect::OpenLink(None));
    assert_eq!(keys(&mut app, "$hhgx"), Effect::OpenLink(None));
    assert_eq!(keys(&mut app, "Gk0gx"), Effect::OpenLink(None));
    assert_eq!(keys(&mut app, "Ggx"), Effect::OpenLink(None));
    assert_eq!(
        keys(&mut app, "hhgx"),
        Effect::OpenLink(Some(
            "https://example.org/wiki/Rust_(language)".parse().unwrap()
        ))
    );
}

#[test]
fn ctrl_c_confirms_quit_in_idle_output_without_clearing_the_draft() {
    let mut app = demo();
    app.update(Update::Append(Entry::Notice("result".into())));
    app.paste("draft");
    ctrl(&mut app, 'k');
    screen(&mut app, 54, 12);
    assert_eq!(ctrl(&mut app, 'c'), Effect::None);
    assert!(screen(&mut app, 54, 12).contains("Press Ctrl-C again to quit"));
    // An intervening key cancels confirmation, even when it starts a selection.
    keys(&mut app, "v");
    assert_eq!(ctrl(&mut app, 'c'), Effect::None);
    assert_eq!(app.draft(), "draft");
    assert_eq!(ctrl(&mut app, 'c'), Effect::Send(Action::Quit));
}

#[test]
fn kitty_keeps_myanmar_marks_with_their_letters_across_redraws() {
    let mut app = demo();
    app.kitty = true;
    let mut tty = Terminal::new(TestBackend::new(80, 16)).unwrap();
    app.update(Update::Delta("မြန်မာစာ".into()));
    tty.draw(|f| app.render(f)).unwrap();
    app.update(Update::Delta(" ကျောင်းX".into()));
    app.paste("မင်္ဂလာပါX");
    press(&mut app, Left);
    tty.draw(|f| app.render(f)).unwrap();
    let pos = tty.get_cursor_position().unwrap();
    let buf = tty.backend().buffer();
    // Kitty advances one cell per base with its marks, including spacing vowels.
    for (i, expected) in ["မြ", "န်", "မာ", "စာ", " ", "ကျော", "င်း", "X"]
        .iter()
        .enumerate()
    {
        assert_eq!(buf[(2 + i as u16, 1)].symbol(), *expected);
    }
    assert_eq!(pos.x, 8);
    assert_eq!(buf[pos].symbol(), "X");
    let mut down = mouse(MouseEventKind::Down(MouseButton::Left), 1);
    down.column = 9;
    app.mouse(down);
    tty.draw(|f| app.render(f)).unwrap();
    assert_eq!(keys(&mut app, "vy"), Effect::Copy("X".into()));
}

#[test]
fn moving_the_caret_preserves_burmese_text_even_across_a_wrap() {
    // The editor can wrap inside a conjunct. Redrawing the caret must neither
    // drop its marks nor duplicate a letter from the next row.
    for (width, text) in [
        (80, "ကို"),
        (15, "TestCodeကမ္ဘာABC"),
        (15, "TestCodesမင်္ဂလာပါABC"),
    ] {
        let mut app = demo();
        app.kitty = true;
        app.paste(text);
        for _ in text.chars() {
            press(&mut app, Left);
            let view = screen(&mut app, width, 16);
            let visible = view.split_whitespace().collect::<String>();
            assert!(visible.contains(text), "{view}");
        }
    }
}

#[test]
fn kitty_keeps_a_spacing_vowel_with_its_base_at_a_soft_wrap() {
    let mut app = demo();
    app.kitty = true;
    app.update(Update::Delta("မြန်မာစာမင်္ဂလာပါX".into()));
    // At 13 layout columns the final vowel falls on the next row.
    let text = screen(&mut app, 15, 12);
    assert!(text.contains("မြန်မာစာမင်္ဂလာပါ\n X"), "{text}");

    // The same wrap inside a compact prompt starts two cells farther right.
    app.update(Update::Append(Entry::User {
        text: "မြန်မာစာမင်္ဂလာပါX".into(),
        images: 0,
        literal: false,
    }));
    let text = screen(&mut app, 17, 14);
    assert!(text.contains("▍ မြန်မာစာမင်္ဂလာပါ\n ▍ X"), "{text}");
}

#[test]
fn session_picker_filters_notes_and_resumes_by_id_even_with_duplicate_titles() {
    let mut app = demo();
    app.update(Update::Sessions {
        title: "Bookmarks",
        choices: ["Refactor", "Review tests"]
            .into_iter()
            .enumerate()
            .map(|(n, note)| SessionChoice {
                id: format!("20261228-12000{n}-abc123"),
                label: "★ Update validation".into(),
                detail: note.into(),
            })
            .collect(),
    });
    for width in [38, 90] {
        let view = screen(&mut app, width, 14);
        assert!(
            view.contains("Bookmarks") && view.contains("Review tests"),
            "{view}"
        );
    }
    let narrow = screen(&mut app, 38, 14);
    assert!(
        narrow.contains("120000-abc123") && narrow.contains("120001-abc123"),
        "{narrow}"
    );
    app.paste("TESTS");
    let view = screen(&mut app, 60, 14);
    assert!(
        !view.contains("Refactor") && view.contains("Review tests"),
        "{view}"
    );
    assert_eq!(
        press(&mut app, Enter),
        Effect::Send(Action::Submit("/resume 20261228-120001-abc123".into()))
    );
}

#[test]
fn late_wait_update_cannot_reopen_a_submitted_question() {
    let mut app = answering(&[&["Local"]]);
    assert!(matches!(
        press(&mut app, Enter),
        Effect::Send(Action::Answer { .. })
    ));
    app.update(Update::WaitForInput("form".into()));
    assert!(app.questions.is_empty());
}

fn answering(options: &[&[&str]]) -> State {
    use freehand_core::questions::{Question, Questions};
    let mut app = demo();
    app.paste("keep this draft");
    app.update(Update::Ask(Questions {
        id: "form".into(),
        questions: options
            .iter()
            .enumerate()
            .map(|(i, choices)| Question {
                title: format!("Pick {}?", i + 1),
                options: choices.iter().map(|&s| s.to_owned()).collect(),
            })
            .collect(),
        blocking: false,
    }));
    press(&mut app, F(2));
    app
}

fn answered(app: &State, answers: Vec<Answer>) -> Effect {
    Effect::Send(Action::Answer {
        session: app.view.id.clone(),
        id: "form".into(),
        answers: Some(answers),
    })
}

#[test]
fn review_is_required_and_only_confirmed_choices_count() {
    let mut app = answering(&[&["CSV", "JSON"], &[], &["Yes", "No"]]);
    for key in [
        Down,
        Right,
        Char('a'),
        BackTab,
        Tab,
        Char('2'),
        Tab,
        Char('1'),
    ] {
        assert_eq!(press(&mut app, key), Effect::None);
    }
    let review = screen(&mut app, 80, 14);
    for text in ["Review answers", "Not answered", "a2", "Yes"] {
        assert!(review.contains(text), "{review}");
    }
    app.paste("not an answer");
    assert_eq!(press(&mut app, Enter), Effect::None);
    assert!(screen(&mut app, 52, 9).contains("Pick 1?"));
    for key in [Enter, Left, Up, Right, Tab, Right, Esc] {
        assert_eq!(press(&mut app, key), Effect::None);
    }
    assert_eq!(app.draft(), "keep this draft");
    press(&mut app, F(2));
    let review = screen(&mut app, 64, 12);
    assert!(
        review.contains("JSON") && !review.contains("CSV"),
        "{review}"
    );
    // Jump back to the second answer and edit it without touching the others.
    for key in [Char('2'), Backspace, Char('3'), Enter, Right] {
        assert_eq!(press(&mut app, key), Effect::None);
    }
    assert_eq!(
        press(&mut app, Enter),
        answered(&app, vec![Choice(1), Text("a3".into()), Choice(0)])
    );
    assert_eq!(app.draft(), "keep this draft");
}

#[test]
fn number_shortcuts_only_pick_options_outside_the_typing_row() {
    let mut app = answering(&[&["Yes", "No"]]);
    assert_eq!(press(&mut app, Char('2')), answered(&app, vec![Choice(1)]));
    let mut app = answering(&[&["Yes", "No"]]);
    for key in [Char('3'), Char('1'), Char('2')] {
        assert_eq!(press(&mut app, key), Effect::None);
    }
    assert_eq!(
        press(&mut app, Enter),
        answered(&app, vec![Text("12".into())])
    );
    let mut app = answering(&[&["Yes", "No"]]);
    app.paste("1\n2");
    assert_eq!(
        press(&mut app, Enter),
        answered(&app, vec![Text("1 2".into())])
    );
}

#[test]
fn compact_review_can_scroll_and_skip_without_mutating_the_prompt() {
    let mut app = answering(&[&["JSON", "CSV"], &[], &[]]);
    assert!(screen(&mut app, 14, 5).contains("PgDn"));
    press(&mut app, Char('1'));
    app.paste("long custom answer with unicode: café 形式");
    press(&mut app, Enter);
    app.paste("End of review");
    press(&mut app, Enter);
    assert!(screen(&mut app, 36, 7).contains("PgDn"));
    assert!(!screen(&mut app, 80, 11).contains("PgDn"));
    let first = screen(&mut app, 27, 6);
    assert!(
        first.contains("Pick 1?") && first.contains("JSON"),
        "{first}"
    );
    for _ in 0..3 {
        press(&mut app, PageDown);
    }
    let last = screen(&mut app, 27, 6);
    assert!(
        last.contains("Pick 3?") && last.contains("End of review"),
        "{last}"
    );
    press(&mut app, PageUp);
    assert_ne!(screen(&mut app, 27, 6), last);
    assert_eq!(
        press(&mut app, F(3)),
        Effect::Send(Action::Answer {
            session: app.view.id.clone(),
            id: "form".into(),
            answers: None,
        })
    );
    assert!(app.questions.is_empty());
    assert_eq!(app.draft(), "keep this draft");
}

#[test]
fn delivered_answer_does_not_shift_an_open_history_search() {
    let mut app = demo();
    app.paste("first prompt");
    press(&mut app, Enter);
    ctrl(&mut app, 'r');
    app.update(Update::Append(Entry::User {
        text: "Reply to form:\nWhere?\n/alpha".into(),
        literal: true,
        images: 0,
    }));
    press(&mut app, Enter);
    assert_eq!(app.draft(), "first prompt");
}

#[test]
fn delivered_answer_does_not_replace_a_draft_during_history_navigation() {
    let mut app = demo();
    app.paste("previous");
    press(&mut app, Enter);
    app.paste("keep this draft");
    press(&mut app, Up);
    assert_eq!(app.draft(), "previous");
    app.update(Update::Append(Entry::User {
        text: "Reply to form:\nWhere?\n/alpha".into(),
        literal: true,
        images: 0,
    }));
    press(&mut app, Down);
    assert_eq!(app.draft(), "keep this draft");
}

#[test]
fn reopened_custom_answer_that_matches_an_option_still_accepts_digits() {
    let mut app = answering(&[&["local", "cloud"]]);
    let form = app.questions.front().unwrap().request.clone();
    app.paste("local");
    let Effect::Send(Action::Answer { answers, .. }) = press(&mut app, Enter) else {
        panic!()
    };
    app.update(Update::Reopen(freehand_core::questions::Reply {
        form,
        answers,
    }));
    press(&mut app, F(2));
    assert_eq!(press(&mut app, Char('2')), Effect::None);
    assert_eq!(
        press(&mut app, Enter),
        answered(&app, vec![Text("local2".into())])
    );
}

#[test]
fn reopened_choice_remains_visible_when_the_terminal_shrinks() {
    let mut app = answering(&[&["A", "B", "C", "D", "E", "F"]]);
    let form = app.questions.front().unwrap().request.clone();
    let Effect::Send(Action::Answer { answers, .. }) = press(&mut app, Char('6')) else {
        panic!()
    };
    app.update(Update::Reopen(freehand_core::questions::Reply {
        form,
        answers,
    }));
    press(&mut app, F(2));
    assert!(screen(&mut app, 80, 20).contains("› 6. F"));
    let narrow = screen(&mut app, 24, 5);
    assert!(narrow.contains("› 6. F"), "{narrow}");
}

#[test]
fn held_shortcuts_cannot_confirm_the_next_answer_or_submit_review() {
    use crossterm::event::KeyEventKind::Repeat;
    let mut app = answering(&[&["A", "B"], &["C", "D"]]);
    assert_eq!(press(&mut app, Char('2')), Effect::None);
    let repeated = |code| KeyEvent::new_with_kind(code, KeyModifiers::NONE, Repeat);
    assert_eq!(app.key(repeated(Char('2'))), Effect::None);
    let page = screen(&mut app, 50, 10);
    assert!(page.contains("Question 2 of 2"), "{page}");
    assert_eq!(press(&mut app, Enter), Effect::None);
    assert_eq!(app.key(repeated(Enter)), Effect::None);
    assert!(screen(&mut app, 50, 10).contains("Review answers"));
    assert_eq!(
        press(&mut app, Enter),
        answered(&app, vec![Choice(1), Choice(0)])
    );
}

#[test]
fn long_session_previews_can_be_read_without_losing_the_selection() {
    let mut app = demo();
    app.update(Update::Sessions {
        title: "Search results",
        choices: ["First", "Second"]
            .map(|label| SessionChoice {
                id: label.to_lowercase(),
                label: label.to_owned(),
                detail: format!("Start {} end-{label}", "abcde".repeat(36)),
            })
            .into(),
    });
    let first = screen(&mut app, 60, 14);
    assert!(first.contains("Start") && first.contains('→'), "{first}");
    for _ in 0..8 {
        press(&mut app, Right);
    }
    let last = screen(&mut app, 60, 14);
    assert!(last.contains("end-First") && last.contains('←'), "{last}");
    press(&mut app, Down);
    let next = screen(&mut app, 60, 14);
    assert_eq!(next.matches("Start").count(), 2, "{next}");
    press(&mut app, Right);
    let wide = screen(&mut app, 210, 14);
    assert!(wide.contains("end-Second"), "{wide}");
    assert_eq!(
        press(&mut app, Enter),
        Effect::Send(Action::Submit("/resume second".into()))
    );
}

#[test]
fn session_preview_survives_tall_drafts_and_unusual_bookmark_text() {
    let mut app = demo();
    app.paste(&"draft\n".repeat(10));
    app.update(Update::Sessions {
        title: "Bookmarks",
        choices: vec![SessionChoice {
            id: "chat".into(),
            label: "Saved note".into(),
            detail: format!("Start\t{} end", "界e\u{301}".repeat(20)),
        }],
    });
    for height in [13, 8, 24] {
        let view = screen(&mut app, 36, height);
        assert!(view.contains("Start") && view.contains('→'), "{view}");
    }
    press(&mut app, Right);
    let view = screen(&mut app, 36, 8);
    assert!(
        view.contains('←') && view.contains('界') && view.contains("e\u{301}"),
        "{view}"
    );
    app.paste("saved");
    let view = screen(&mut app, 36, 8);
    assert!(view.contains("Start") && !view.contains('←'), "{view}");
    press(&mut app, Esc);
    assert_eq!(app.editor.lines().len(), 11);
}
