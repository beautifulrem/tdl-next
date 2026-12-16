use super::*;

/// The banner sits between the view and the footer, and the dialog walks a self-updating
/// copy from the offer through the install to the restart it needs.
#[test]
fn update_banner_and_dialog_carry_an_install_through_to_the_restart() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
    let before = screen(&mut app, (80, 24));
    // No offer: `u` and `U` change nothing.
    assert!(app.handle_key(key(KeyCode::Char('u'))).is_none());
    assert!(app.handle_key(key(KeyCode::Char('U'))).is_none());
    assert!(!app.show_update);
    assert_eq!(screen(&mut app, (80, 24)), before);

    app.apply_worker_update(WorkerUpdate::UpdateAvailable(update_offer(None)));
    let buf = draw(&mut app, (80, 24));
    assert_layout_invariants(&buf, TuiView::Transfers);
    let lines = buffer_lines(&buf);
    assert!(lines[22].starts_with("↑ tdln 0.1.7 is available · you have 0.1.6"));
    assert!(lines[22].ends_with("u update   U dismiss"), "{lines:#?}");
    assert!(lines[23].starts_with("p pause") && lines[23].ends_with("? help"));
    assert_eq!(lines[0], before[0], "the header stays put");

    // `u` opens the dialog; it owns the keyboard, mouse and paste until closed.
    assert!(app.handle_key(key(KeyCode::Char('u'))).is_none());
    assert!(app.show_update);
    let text = screen(&mut app, (80, 24)).join("\n");
    for want in [
        "Update tdln",
        "release binary",
        "tdln 0.1.7 is available · you have 0.1.6",
        "Release notes",
        "https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.7",
        "Enter update now   s skip 0.1.7   Esc later",
    ] {
        assert!(text.contains(want), "missing {want:?}:\n{text}");
    }
    assert!(!app.handle_paste("ignored"));
    assert!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })
        .is_none()
    );
    assert!(app.handle_key(key(KeyCode::Char('2'))).is_none());
    assert_eq!(app.active_view, TuiView::Transfers);

    // Enter installs the offered tag; the spinner keeps the screen ticking.
    assert!(matches!(
        app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::InstallUpdate { version }) if version == "0.1.7"
    ));
    assert!(app.is_animating());
    let mut idle = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    idle.update = app.update.clone();
    idle.active_view = TuiView::History;
    assert!(
        idle.is_animating(),
        "the install spinner needs a redraw every tick"
    );
    idle.update = None;
    assert!(!idle.is_animating());
    assert!(
        screen(&mut app, (80, 24))
            .join("\n")
            .contains("Downloading and verifying tdln 0.1.7…")
    );
    // A second Enter does not start a second install.
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    assert!(!app.show_update);
    assert!(screen(&mut app, (80, 24))[22].contains("Installing tdln 0.1.7…"));

    // A fresh offer while installing changes nothing.
    app.apply_worker_update(WorkerUpdate::UpdateAvailable(UpdateOffer {
        latest: "0.1.8".to_string(),
        ..update_offer(None)
    }));
    assert_eq!(
        app.update.as_ref().map(|u| &u.phase),
        Some(&UpdatePhase::Installing)
    );

    app.apply_worker_update(WorkerUpdate::UpdateInstalled {
        version: "0.1.7".to_string(),
    });
    assert_eq!(
        app.update.as_ref().map(|u| &u.phase),
        Some(&UpdatePhase::Installed)
    );
    let lines = screen(&mut app, (80, 24));
    assert!(lines[22].starts_with("✓ tdln 0.1.7 installed · restart tdln to use it"));
    app.handle_key(key(KeyCode::Char('u')));
    let text = screen(&mut app, (80, 24)).join("\n");
    assert!(text.contains("Installed tdln 0.1.7"), "{text}");
    assert!(text.contains("Restart tdln to use it. This session runs 0.1.6"));
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('q'))),
        Some(UiCommand::Quit)
    ));
}

/// A copy a package manager owns gets its command, on one line where the terminal allows;
/// `s` drops the offer for good.
#[test]
fn managed_copies_see_their_command_and_can_skip_the_release() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
    app.apply_worker_update(WorkerUpdate::UpdateAvailable(update_offer(Some(
        CARGO_UPDATE,
    ))));
    app.handle_key(key(KeyCode::Char('u')));
    let wide = screen(&mut app, (120, 32)).join("\n");
    assert!(
        wide.contains("cargo install") && wide.contains(CARGO_UPDATE),
        "{wide}"
    );
    assert!(wide.contains("s skip 0.1.7   Esc close"));
    assert!(!wide.contains("Enter update now"));
    let narrow = screen(&mut app, (80, 24)).join("\n");
    // Too wide for 80 columns: it breaks between words, never inside one.
    for piece in [
        "cargo install --locked --git",
        "https://github.com/beautifulrem/tdl-next.git",
        "--tag v0.1.7",
        "tdl-cli",
    ] {
        assert!(narrow.contains(piece), "{piece:?}:\n{narrow}");
    }

    // Enter only closes: tdln does not replace a binary a package manager owns.
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    assert!(!app.show_update);
    app.handle_key(key(KeyCode::Char('u')));
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('s'))),
        Some(UiCommand::SkipUpdate { version }) if version == "0.1.7"
    ));
    assert!(app.update.is_none() && !app.show_update);
    assert!(screen(&mut app, (80, 24))[23].contains("Saving update preference"));
    app.apply_worker_update(WorkerUpdate::UpdateSkipFinished {
        version: "0.1.7".into(),
        result: Ok(()),
    });
    let lines = screen(&mut app, (80, 24));
    assert!(
        lines[23].contains("Not offering tdln 0.1.7 again"),
        "{lines:#?}"
    );
    assert!(!lines.join("\n").contains("is available"));
}

/// `U` puts the banner away for the session, giving its row back to the view; a failed
/// install comes back with the reason and a retry.
#[test]
fn update_banner_dismisses_and_a_failed_install_can_be_retried() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
    let before = screen(&mut app, (80, 24));
    app.apply_worker_update(WorkerUpdate::UpdateAvailable(update_offer(None)));
    assert_ne!(screen(&mut app, (80, 24)), before);
    assert!(app.handle_key(key(KeyCode::Char('U'))).is_none());
    assert_eq!(screen(&mut app, (80, 24)), before);
    // The same offer again (a later check) does not bring a dismissed banner back.
    app.apply_worker_update(WorkerUpdate::UpdateAvailable(update_offer(None)));
    assert_eq!(screen(&mut app, (80, 24)), before);

    app.handle_key(key(KeyCode::Char('u')));
    app.handle_key(key(KeyCode::Enter));
    app.apply_worker_update(WorkerUpdate::UpdateFailed {
        version: "0.1.7".to_string(),
        message: "checksum mismatch\nfor tdln.tar.gz".to_string(),
    });
    let text = screen(&mut app, (80, 24)).join("\n");
    assert!(text.contains("✗ Couldn't install tdln 0.1.7"), "{text}");
    assert!(text.contains("checksum mismatch for tdln.tar.gz"));
    assert!(text.contains("Enter retry   s skip 0.1.7   Esc close"));
    assert!(matches!(
        app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::InstallUpdate { version }) if version == "0.1.7"
    ));
}

/// Small terminals keep their layout: no banner row below 14 rows, yet `u` still opens a
/// dialog that fits.
#[test]
fn update_notice_fits_small_terminals() {
    for size in [(40, 12), (24, 8), (29, 14)] {
        let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
        let before = screen(&mut app, size);
        app.apply_worker_update(WorkerUpdate::UpdateAvailable(update_offer(Some(
            CARGO_UPDATE,
        ))));
        assert_eq!(screen(&mut app, size), before, "{size:?}");
        app.handle_key(key(KeyCode::Char('u')));
        let lines = screen(&mut app, size);
        let text = lines.join("\n");
        assert!(
            text.contains("Update tdln") || size.0 < 30,
            "{size:?}:\n{text}"
        );
        for line in &lines {
            assert!(
                display_width(line) <= usize::from(size.0),
                "{size:?}: {line:?}"
            );
        }
    }
}
