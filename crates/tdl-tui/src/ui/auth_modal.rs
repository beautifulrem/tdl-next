use qrcode::QrCode;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::kit;
use crate::state::{AuthModal, SignInIntent, TuiApp};
use crate::text::{
    display_width, sanitize_single_line, tail_to_width, truncate_to_width, wrap_to_width,
};

/// An input row: `› value▏` when focused, a dim label otherwise.
fn input_line(
    app: &TuiApp,
    label: &str,
    value: &str,
    focused: bool,
    width: usize,
) -> Line<'static> {
    let theme = &app.theme;
    let marker = if focused { "› " } else { "  " };
    let head = format!("{marker}{label}");
    let budget = width.saturating_sub(display_width(&head));
    let value = sanitize_single_line(value);
    let value = if focused {
        tail_to_width(&format!("{value}▏"), budget)
    } else {
        truncate_to_width(&value, budget)
    };
    Line::from(vec![
        Span::styled(marker, theme.key),
        Span::styled(label.to_string(), theme.muted),
        Span::styled(value, if focused { theme.title } else { theme.base }),
    ])
}

pub(super) fn render_auth_modal(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect) {
    app.ensure_qr_cache();
    let Some(ref modal_state) = app.auth.modal else {
        return;
    };
    let theme = &app.theme;
    let qr_rows: &[String] = if matches!(modal_state, AuthModal::QrLogin { .. }) {
        app.cached_qr_lines()
    } else {
        &[]
    };
    let qr_w = qr_rows.first().map_or(0, |row| display_width(row));
    let qr_fits = qr_w > 0
        && usize::from(area.width.saturating_sub(6)) >= qr_w
        && usize::from(area.height.saturating_sub(8)) >= qr_rows.len();
    let modal_w = if qr_fits { (qr_w + 4).max(60) } else { 60 };
    let modal_w = u16::try_from(modal_w).unwrap_or(u16::MAX).min(area.width);
    // Border plus one column of padding on each side.
    let w = usize::from(modal_w.saturating_sub(4)).max(1);
    let modal_ns = match modal_state {
        AuthModal::ConfirmLogout { namespace, .. } => namespace.as_str(),
        AuthModal::NewNamespace { .. } => "new",
        _ => app.active_namespace.as_str(),
    };
    let ns = sanitize_single_line(modal_ns);

    let (title, mut lines, hints) =
        build_modal_body(app, modal_state, qr_rows, qr_fits, w, area.height);

    if !app.auth_pending()
        && let Some(err) = app.auth.error.as_deref()
    {
        lines.push(Line::default());
        lines.extend(
            wrap_to_width(&format!("✗ {}", sanitize_single_line(err)), w)
                .into_iter()
                .map(|chunk| Line::styled(chunk, theme.err)),
        );
    }
    lines.push(Line::default());
    lines.push(if app.auth_pending() {
        Line::from(vec![
            Span::styled(
                format!("{} ", tdl_core::brand::spinner(app.ticks)),
                theme.accent,
            ),
            Span::styled("Waiting for Telegram…   ", theme.muted),
            Span::styled("Esc", theme.key),
            Span::styled(" close", theme.muted),
        ])
    } else {
        kit::key_hints(theme, hints, w)
    });
    kit::render_modal(frame, theme, area, modal_w, title, &ns, lines);
}

type ModalBody = (
    &'static str,
    Vec<Line<'static>>,
    &'static [(&'static str, &'static str)],
);

fn build_modal_body(
    app: &TuiApp,
    modal_state: &AuthModal,
    qr_rows: &[String],
    qr_fits: bool,
    w: usize,
    area_height: u16,
) -> ModalBody {
    let theme = &app.theme;
    let text = |s: &str, style| Line::styled(truncate_to_width(s, w), style);

    match modal_state {
        AuthModal::NewNamespace { name, intent } => {
            let next_step = match intent {
                SignInIntent::PhoneInput => "Then sign in by phone.",
                SignInIntent::QrLogin => "Then sign in by QR code.",
                SignInIntent::TdataImport => "Then import Desktop data.",
            };
            (
                "New account",
                vec![
                    text("Namespace for new account.", theme.base),
                    text(next_step, theme.muted),
                    Line::default(),
                    input_line(app, "", name, true, w),
                    text("Letters, digits, . _ -", theme.muted),
                ],
                &[("Enter", "next"), ("Esc", "cancel")],
            )
        }
        AuthModal::PhoneInput { phone } => (
            "Sign in",
            vec![
                text("Your phone number, with the country code.", theme.base),
                Line::default(),
                input_line(app, "", phone, true, w),
                text("e.g. +15550100", theme.muted),
            ],
            &[("Enter", "send code"), ("Esc", "cancel")],
        ),
        AuthModal::CodeInput { token, code } => (
            "Login code",
            vec![
                text(
                    &format!(
                        "Telegram sent a code to {}.",
                        sanitize_single_line(&token.phone)
                    ),
                    theme.base,
                ),
                Line::default(),
                input_line(app, "", code, true, w),
            ],
            &[("Enter", "sign in"), ("Esc", "cancel")],
        ),
        AuthModal::PasswordInput {
            challenge,
            password,
        } => {
            let mut lines = vec![text("This account has two-step verification.", theme.base)];
            if let Some(hint) = challenge.hint.as_deref() {
                lines.push(text(
                    &format!("Hint: {}", sanitize_single_line(hint)),
                    theme.muted,
                ));
            }
            lines.push(Line::default());
            lines.push(input_line(
                app,
                "",
                &"•".repeat(password.chars().count()),
                true,
                w,
            ));
            ("Password", lines, &[("Enter", "verify"), ("Esc", "cancel")])
        }
        AuthModal::QrLogin {
            login_url,
            expires_unix,
            status,
        } => build_qr_modal_body(app, login_url, *expires_unix, status, qr_rows, qr_fits, w),
        AuthModal::ConfirmLogout {
            namespace,
            next_sign_in,
            ..
        } => {
            if next_sign_in.is_some() {
                (
                    "Clear profile",
                    vec![
                        text(&format!("Clear stale {namespace}?"), theme.title),
                        text("No credentials saved.", theme.base),
                        text("Deletes local data.", theme.muted),
                    ],
                    &[("y", "clear"), ("Esc", "cancel")],
                )
            } else {
                (
                    "Log out",
                    vec![
                        text(&format!("Log out of {namespace}?"), theme.title),
                        text("This ends the session on Telegram's servers.", theme.base),
                    ],
                    &[("y", "log out"), ("n Esc", "keep")],
                )
            }
        }
        AuthModal::TdataImport {
            path,
            passcode,
            editing_passcode,
            inspection,
            selected_account,
        } => build_tdata_modal_body(
            app,
            path,
            passcode,
            *editing_passcode,
            inspection.as_ref(),
            *selected_account,
            (w, usize::from(area_height.saturating_sub(11)).max(1)),
        ),
    }
}

fn build_qr_modal_body(
    app: &TuiApp,
    login_url: &str,
    expires_unix: i32,
    status: &str,
    qr_rows: &[String],
    qr_fits: bool,
    w: usize,
) -> ModalBody {
    let theme = &app.theme;
    let text = |s: &str, style| Line::styled(truncate_to_width(s, w), style);
    let mut lines = vec![text(&sanitize_single_line(status), theme.base)];
    if login_url.is_empty() {
        lines.push(text("Waiting for a QR code…", theme.muted));
    } else if qr_fits {
        let qr = if theme.color_mode == crate::config::TuiColorMode::Mono {
            Style::default()
        } else {
            Style::default().fg(Color::Black).bg(Color::White)
        };
        lines.extend(
            qr_rows
                .iter()
                .map(|row| Line::styled(row.clone(), qr).centered()),
        );
        lines.push(text(
            "Telegram › Settings › Devices › Link Desktop Device",
            theme.muted,
        ));
    } else {
        lines.extend(
            wrap_to_width(login_url, w)
                .into_iter()
                .map(|chunk| Line::styled(chunk, theme.key)),
        );
    }
    if !login_url.is_empty() {
        let remaining = crate::qr_seconds_remaining(expires_unix);
        lines.push(text(&format!("expires in {remaining}s"), theme.muted));
    }
    let hints: &[(&str, &str)] = if login_url.is_empty() {
        &[("Enter", "retry"), ("Esc", "cancel")]
    } else {
        &[("Enter", "check now"), ("Esc", "cancel")]
    };
    ("Scan to sign in", lines, hints)
}

fn build_tdata_modal_body(
    app: &TuiApp,
    path: &str,
    passcode: &str,
    editing_passcode: bool,
    inspection: Option<&tdl_engine::TdataInspection>,
    selected_account: usize,
    (w, max_accounts): (usize, usize),
) -> ModalBody {
    let theme = &app.theme;
    let text = |s: &str, style| Line::styled(truncate_to_width(s, w), style);
    let mut lines = vec![
        input_line(app, "Folder    ", path, !editing_passcode, w),
        input_line(
            app,
            "Passcode  ",
            &"•".repeat(passcode.chars().count()),
            editing_passcode,
            w,
        ),
    ];
    if path.is_empty() && !editing_passcode {
        lines.push(text(
            "Leave the folder blank to find it automatically.",
            theme.muted,
        ));
    }
    if let Some(insp) = inspection {
        lines.push(Line::default());
        if insp.accounts.is_empty() {
            lines.push(text("No accounts found in this tdata folder.", theme.muted));
        } else {
            let (start, end) =
                super::visible_window(selected_account, insp.accounts.len(), max_accounts);
            for (idx, acc) in insp.accounts[start..end].iter().enumerate() {
                let abs_idx = start + idx;
                let picked = abs_idx == selected_account;
                lines.push(Line::from(vec![
                    Span::styled(if picked { "● " } else { "○ " }, theme.accent),
                    Span::styled(
                        truncate_to_width(
                            &format!(
                                "account {} · user {} · DC {}",
                                acc.index, acc.user_id, acc.main_dc
                            ),
                            w.saturating_sub(2),
                        ),
                        if picked { theme.title } else { theme.base },
                    ),
                ]));
            }
        }
    }
    (
        "Import Telegram Desktop",
        lines,
        &[
            ("Tab", "field"),
            ("F2", "inspect"),
            ("Enter", "import"),
            ("Esc", "cancel"),
        ],
    )
}

pub(crate) fn qr_render_lines(login_url: &str) -> Vec<String> {
    if login_url.is_empty() {
        return Vec::new();
    }
    let Ok(code) = QrCode::new(login_url.as_bytes()) else {
        return Vec::new();
    };
    code.render::<qrcode::render::unicode::Dense1x2>()
        .quiet_zone(true)
        .dark_color(qrcode::render::unicode::Dense1x2::Dark)
        .light_color(qrcode::render::unicode::Dense1x2::Light)
        .build()
        .lines()
        .map(ToString::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use tdl_core::Namespace;

    use crate::state::AuthModal;
    use crate::tests::mono_app;

    use super::render_auth_modal;

    #[test]
    fn confirm_logout_modal_header_shows_target_namespace_not_active() {
        let mut app = mono_app();
        app.active_namespace = Namespace::new("default").expect("default");
        app.auth.modal = Some(AuthModal::ConfirmLogout {
            namespace: Namespace::new("work").expect("work"),
            revision: None,
            next_sign_in: None,
        });

        let mut term = Terminal::new(TestBackend::new(80, 20)).expect("terminal");
        term.draw(|f| render_auth_modal(f, &mut app, f.area()))
            .expect("draw");
        let buf = term.backend().buffer();
        let all_text: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            all_text.contains("Log out") && all_text.contains("work"),
            "missing target namespace in modal:\n{all_text}"
        );
        assert!(
            !all_text.contains("default"),
            "ConfirmLogout modal must not display active namespace 'default' when logging out 'work':\n{all_text}"
        );
    }

    #[test]
    fn new_namespace_and_recovery_modals_stay_readable_at_30_columns() {
        let draw_30 = |app: &mut crate::state::TuiApp| {
            let mut term = Terminal::new(TestBackend::new(30, 14)).expect("terminal");
            term.draw(|f| render_auth_modal(f, app, f.area()))
                .expect("draw");
            let buf = term.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let mut app = mono_app();
        app.auth.modal = Some(AuthModal::NewNamespace {
            name: "work".to_string(),
            intent: crate::state::SignInIntent::PhoneInput,
        });
        let text = draw_30(&mut app);
        assert!(text.contains("New account"), "{text}");
        assert!(text.contains("work"), "{text}");
        assert!(text.contains("Enter next"), "{text}");
        assert!(text.contains("Esc cancel"), "{text}");

        app.auth.modal = Some(AuthModal::ConfirmLogout {
            namespace: Namespace::new("default").expect("default"),
            revision: None,
            next_sign_in: Some(crate::state::SignInIntent::QrLogin),
        });
        let text = draw_30(&mut app);
        assert!(text.contains("Clear profile"), "{text}");
        assert!(text.contains("No credentials saved."), "{text}");
        assert!(text.contains("Deletes local data."), "{text}");
        assert!(text.contains("y clear"), "{text}");
        assert!(text.contains("Esc cancel"), "{text}");
    }
}
