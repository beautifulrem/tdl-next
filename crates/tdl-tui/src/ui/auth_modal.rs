use qrcode::QrCode;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::kit;
use crate::state::{AuthModal, TuiApp};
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
        _ => app.active_namespace.as_str(),
    };
    let ns = sanitize_single_line(modal_ns);

    let (title, mut lines, hints) =
        build_modal_body(app, modal_state, qr_rows, qr_fits, w, area.height);

    if let Some(banner) = app.status.as_ref().filter(|b| b.is_error) {
        lines.push(Line::default());
        lines.extend(
            wrap_to_width(&format!("✗ {}", sanitize_single_line(&banner.message)), w)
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

fn build_modal_body(
    app: &TuiApp,
    modal_state: &AuthModal,
    qr_rows: &[String],
    qr_fits: bool,
    w: usize,
    area_height: u16,
) -> (
    &'static str,
    Vec<Line<'static>>,
    &'static [(&'static str, &'static str)],
) {
    let theme = &app.theme;
    let text = |s: &str, style| Line::styled(truncate_to_width(s, w), style);

    match modal_state {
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
        AuthModal::ConfirmLogout { namespace, .. } => (
            "Log out",
            vec![
                text(&format!("Log out of {namespace}?"), theme.title),
                text("This ends the session on Telegram's servers.", theme.base),
            ],
            &[("y", "log out"), ("n Esc", "keep")],
        ),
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
) -> (
    &'static str,
    Vec<Line<'static>>,
    &'static [(&'static str, &'static str)],
) {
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
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let remaining = i64::from(expires_unix).saturating_sub(now).max(0);
    if !login_url.is_empty() {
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
) -> (
    &'static str,
    Vec<Line<'static>>,
    &'static [(&'static str, &'static str)],
) {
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

    use crate::config::{TuiColorMode, TuiConfig};
    use crate::state::{AuthModal, TuiApp};
    use crate::theme::TuiTheme;

    use super::render_auth_modal;

    #[test]
    fn confirm_logout_modal_header_shows_target_namespace_not_active() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.active_namespace = Namespace::new("default").expect("default");
        app.auth.modal = Some(AuthModal::ConfirmLogout {
            namespace: Namespace::new("work").expect("work"),
            revision: None,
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
}
