use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

use super::{centered_rect, kit};
use crate::state::TuiApp;

type HelpSection = (&'static str, &'static [(&'static str, &'static str)]);

// Exit keys come first: a short terminal clips the bottom of the overlay.
const HELP_LEFT: [HelpSection; 2] = [
    (
        "General",
        &[
            ("? Esc", "close Help"),
            ("q", "Quit"),
            ("t", "colors on/off"),
            ("Ctrl+L", "redraw"),
        ],
    ),
    (
        "Move around",
        &[
            ("1-6 Tab", "switch view"),
            ("j k ↑ ↓", "move selection"),
            ("g G", "top / bottom"),
            ("/", "filter this view"),
            ("Enter", "details / open"),
        ],
    ),
];
const HELP_RIGHT: [HelpSection; 3] = [
    (
        "Transfers & Queue",
        &[
            ("p x", "pause / cancel"),
            ("r", "resume download"),
            ("R", "refresh now"),
        ],
    ),
    (
        "Chats",
        &[
            ("h l ← →", "chats / media pane"),
            ("PgUp PgDn", "move one screen"),
            ("/ Enter", "search older media"),
            ("d", "download file"),
        ],
    ),
    (
        "Accounts",
        &[
            ("Enter", "switch account"),
            ("c Q", "sign in or add account (QR)"),
            ("i", "import Telegram Desktop"),
            ("L", "log out / clear profile"),
        ],
    ),
];

fn help_lines(app: &TuiApp, sections: &[HelpSection]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (idx, (title, keys)) in sections.iter().enumerate() {
        if idx > 0 {
            lines.push(Line::default());
        }
        lines.push(Line::styled(*title, app.theme.title));
        for (key, label) in *keys {
            lines.push(Line::from(vec![
                Span::styled(format!("  {key:<8} "), app.theme.key),
                Span::styled(*label, app.theme.base),
            ]));
        }
    }
    lines
}

pub(super) fn render_help_overlay(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let left = help_lines(app, &HELP_LEFT);
    let right = help_lines(app, &HELP_RIGHT);
    let two_columns = area.width >= 76;
    let (w, h) = if two_columns {
        (76, left.len().max(right.len()) + 2)
    } else {
        (49, left.len() + right.len() + 3)
    };
    let modal = centered_rect(area, w, u16::try_from(h).unwrap_or(u16::MAX));
    frame.render_widget(Clear, modal);
    let block = kit::panel(&app.theme, "Keyboard", None, true, modal.width)
        .title_bottom(kit::key_hints(&app.theme, &[("Esc", "close")], 12).right_aligned());
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if two_columns {
        let [l, r] = Layout::horizontal([Constraint::Length(27), Constraint::Min(0)]).areas(inner);
        frame.render_widget(Paragraph::new(left), l);
        frame.render_widget(Paragraph::new(right), r);
    } else {
        let mut lines = left;
        lines.push(Line::default());
        lines.extend(right);
        frame.render_widget(Paragraph::new(lines), inner);
    }
}
