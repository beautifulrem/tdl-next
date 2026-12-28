mod signin;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::path::PathBuf;
use tdl_core::Namespace;
use tdl_engine::{TdataAccountSummary, TdataInspection};

use super::*;
use crate::state::WorkerUpdate;
use crate::tests::mono_app;

#[test]
fn number_keys_follow_the_visible_tabs_and_ignore_unknown_numbers() {
    let mut app = mono_app();
    app.set_view(TuiView::History);
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    for (digit, view) in ('1'..='9').zip(TuiView::ALL) {
        app.handle_key(key(digit));
        assert_eq!(app.active_view, view);
    }
    let before = app.active_view;
    for digit in ('1'..='9').skip(TuiView::ALL.len()).chain(['0']) {
        assert!(app.handle_key(key(digit)).is_none());
        assert_eq!(app.active_view, before);
    }
}

#[test]
fn switching_views_drops_the_list_filter() {
    let mut app = mono_app();
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    app.handle_key(key('4'));
    for c in "/remi".chars() {
        app.handle_key(key(c));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.filter_query, "remi");
    app.handle_key(key('3'));
    assert!(app.filter_query.is_empty());
    assert!(!app.filter_active);
}

#[test]
fn authenticated_accounts_keys_open_new_namespace_modal() {
    let mut app = mono_app();
    app.set_view(TuiView::Accounts);
    app.accounts.entries[0].authenticated = true;

    for (code, expected_intent) in [
        (KeyCode::Char('c'), crate::state::SignInIntent::PhoneInput),
        (KeyCode::Char('Q'), crate::state::SignInIntent::QrLogin),
        (KeyCode::Char('i'), crate::state::SignInIntent::TdataImport),
    ] {
        app.auth.modal = None;
        app.status = None;
        let cmd = app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        assert!(matches!(cmd, None | Some(UiCommand::RefreshAll)));
        assert!(matches!(
            app.auth.modal,
            Some(AuthModal::NewNamespace {
                ref name,
                intent,
            }) if name.is_empty() && intent == expected_intent
        ));
        assert!(app.status.is_none());
    }
}

#[test]
fn sign_in_keys_work_from_any_view() {
    for view in [
        TuiView::Transfers,
        TuiView::Queue,
        TuiView::Chats,
        TuiView::Network,
    ] {
        let mut app = mono_app();
        app.set_view(view);
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert_eq!(app.active_view, TuiView::Accounts);
        assert!(matches!(app.auth.modal, Some(AuthModal::PhoneInput { .. })));

        app.auth.modal = None;
        app.set_view(view);
        let cmd = app.handle_key(KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::SHIFT));
        assert!(matches!(cmd, Some(UiCommand::LoginQrStart { .. })));
        assert!(matches!(app.auth.modal, Some(AuthModal::QrLogin { .. })));

        app.auth.modal = None;
        app.set_view(view);
        app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        assert!(matches!(
            app.auth.modal,
            Some(AuthModal::TdataImport { .. })
        ));
    }
}

#[test]
fn logout_does_not_target_a_hidden_account() {
    let mut app = mono_app();
    app.set_view(TuiView::Accounts);
    app.accounts.entries[0].authenticated = true;
    app.filter_query = "absent".into();
    assert!(app.filtered_accounts().is_empty());
    for c in ['L', 'y'] {
        let cmd = app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        assert!(!matches!(cmd, Some(UiCommand::Logout(_))));
        assert!(app.auth.modal.is_none());
    }
}

#[test]
fn metadata_only_account_opens_confirm_logout_with_pending_sign_in() {
    let mut app = mono_app();
    app.set_view(TuiView::Accounts);
    app.accounts.entries[0].user_id = Some(42);
    for (c, expected_intent) in [
        ('c', crate::state::SignInIntent::PhoneInput),
        ('Q', crate::state::SignInIntent::QrLogin),
        ('i', crate::state::SignInIntent::TdataImport),
    ] {
        app.auth.modal = None;
        app.status = None;
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        assert!(matches!(
            app.auth.modal,
            Some(AuthModal::ConfirmLogout {
                ref namespace,
                next_sign_in: Some(intent),
                ..
            }) if *namespace == app.active_namespace && intent == expected_intent
        ));
        assert!(app.status.is_none());
    }
}

#[test]
fn logout_requires_y_confirmation() {
    let mut app = mono_app();
    app.set_view(TuiView::Accounts);
    let ns = app.active_namespace.clone();
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::NONE))
            .is_none()
    );
    assert!(matches!(
        app.auth.modal,
        Some(AuthModal::ConfirmLogout { .. })
    ));

    let cancelled = app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
    assert!(cancelled.is_none());
    assert!(app.auth.modal.is_none());

    app.auth.modal = Some(AuthModal::ConfirmLogout {
        namespace: ns.clone(),
        revision: None,
        next_sign_in: None,
    });
    let confirmed = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert!(matches!(confirmed, Some(UiCommand::Logout(Some(target))) if target == ns));
}

#[test]
fn enter_on_active_namespace_is_noop_with_banner() {
    use crate::state::AccountEntry;
    use tdl_core::Namespace;

    let mut app = mono_app();
    app.set_view(TuiView::Accounts);
    let cmd = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(cmd.is_none());
    let status = app.status.as_ref().expect("active namespace banner");
    assert!(!status.is_error);
    assert!(status.message.contains("already the active namespace"));

    let other = Namespace::new("other").expect("namespace");
    app.accounts.entries.push(AccountEntry {
        namespace: other.clone(),
        authenticated: false,
        app_kind: "builtin".to_string(),
        home_dc: 0,
        user_id: None,
        username: None,
    });
    app.accounts.selected = 1;
    let cmd = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(cmd, Some(UiCommand::SwitchNamespace(target)) if target == other));
}

#[test]
fn enter_waits_for_a_pending_switch_before_starting_another() {
    use crate::state::AccountEntry;

    let mut app = mono_app();
    app.set_view(TuiView::Accounts);
    for name in ["b", "c"] {
        app.accounts.entries.push(AccountEntry {
            namespace: Namespace::new(name).expect("namespace"),
            authenticated: false,
            app_kind: "builtin".to_string(),
            home_dc: 0,
            user_id: None,
            username: None,
        });
    }
    let enter = || KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    app.accounts.selected = 1;
    assert!(matches!(
        app.handle_key(enter()),
        Some(UiCommand::SwitchNamespace(_))
    ));

    app.accounts.selected = 2;
    assert!(
        app.handle_key(enter()).is_none(),
        "a second switch must wait for the first"
    );
    assert_eq!(app.active_namespace.as_str(), "b");
    assert!(
        app.status
            .as_ref()
            .is_some_and(|s| s.message.contains("'b'"))
    );

    // Once b's own data arrives the switch is confirmed and Enter works again.
    app.apply_worker_update(WorkerUpdate::HistoryLoaded {
        namespace: app.active_namespace.clone(),
        history: Vec::new(),
    });
    assert!(matches!(
        app.handle_key(enter()),
        Some(UiCommand::SwitchNamespace(target)) if target.as_str() == "c"
    ));
}

#[test]
fn chats_reload_key_reloads_media_when_media_pane_focused_and_dialogs_otherwise() {
    let mut app = mono_app();
    app.active_view = TuiView::Chats;
    let peer = tdl_protocol::PeerRefData {
        id: 2001,
        kind: tdl_protocol::PeerIdKind::Channel,
        access_hash: Some(42),
    };
    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: Namespace::default(),
        dialogs: vec![tdl_protocol::DialogSummary {
            peer: peer.clone(),
            title: "Channel".to_string(),
            username: Some("chan".to_string()),
            is_broadcast: true,
            is_megagroup: false,
            is_forum: true,
            noforwards: false,
        }],
        error: None,
    });

    let r_key = KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE);
    app.chats.focus = ChatsPaneFocus::ChatsList;
    assert!(matches!(
        app.handle_key(r_key),
        Some(UiCommand::LoadDialogs)
    ));

    app.chats.focus = ChatsPaneFocus::MediaList;
    app.chats.dialogs[0].loaded = true;
    app.chats.dialogs[0].next_before = Some(17);
    let command = app.handle_key(r_key).expect("refresh media");
    assert!(
        matches!(&command,UiCommand::LoadChatMedia { peer:p,is_forum:true,before:0 } if p==&peer)
    );
    app.command_not_sent(command, false);
    let chat = &app.chats.dialogs[0];
    assert!(chat.loaded && chat.loading_before.is_none());
    assert_eq!(chat.next_before, Some(17));
}

#[test]
fn uppercase_ctrl_c_quits_and_slash_is_ignored_on_network_view() {
    let mut app = mono_app();
    assert!(matches!(
        app.handle_key(KeyEvent::new(
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        )),
        Some(UiCommand::Quit)
    ));

    app.active_view = TuiView::Network;
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE))
            .is_none()
    );
    assert!(
        !app.filter_active,
        "Network view does not filter diagnostics and must ignore '/'"
    );

    app.active_view = TuiView::Transfers;
    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
    assert!(app.filter_active);
}
