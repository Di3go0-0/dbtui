//! Drawing of the picker of where a script runs.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};

use crate::ui::state::{AppState, ConnStatus};
use crate::ui::theme::Theme;

const MAX_WIDTH: u16 = 100;
const MAX_HEIGHT: u16 = 22;

pub fn render(frame: &mut Frame, state: &AppState, theme: &Theme, area: Rect) {
    let Some(picker) = &state.dialogs.target_picker else {
        return;
    };
    let columns = state.target_columns();

    let width = MAX_WIDTH.min(area.width.saturating_sub(2)).max(1);
    let height = MAX_HEIGHT.min(area.height.saturating_sub(2)).max(1);
    let popup = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width.min(area.width),
        height.min(area.height),
    );
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(" Run script in ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.dialog_bg));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let [lists, footer] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).areas(inner);
    // Equal shares, whatever the number of columns: the layout does not jump
    // when the cursor moves between engines.
    let shares = Layout::horizontal(
        [Constraint::Ratio(1, columns.len().max(1) as u32)].repeat(columns.len().max(1)),
    )
    .split(lists);

    for (i, (column, share)) in columns.iter().zip(shares.iter()).enumerate() {
        let focused = i == picker.column;
        let title = match focused && (picker.filtering || !picker.filter.is_empty()) {
            true => format!(" {} /{} ", column.title, picker.filter),
            false => format!(" {} ", column.title),
        };
        let border = if focused {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.separator)
        };
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(border);
        if column.items.is_empty() {
            let hint = Paragraph::new(column.hint)
                .style(Style::default().fg(theme.dim))
                .block(block);
            frame.render_widget(hint, *share);
            continue;
        }
        let items = column.items.iter().map(|name| {
            let mut spans = Vec::new();
            if i == 0 {
                let connected = state.conn_status(name) == Some(&ConnStatus::Connected);
                let (icon, style) = theme.connection_indicator(connected);
                spans.push(Span::styled(icon, style));
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(
                name.as_str(),
                Style::default().fg(theme.topbar_fg),
            ));
            ListItem::new(Line::from(spans))
        });
        // Columns to the right of the focused one are a preview: nothing in
        // them is part of the choice yet.
        let mut list_state = ListState::default();
        if i <= picker.column {
            list_state.select(Some(picker.cursor(i)));
        }
        let highlight = if focused {
            Style::default()
                .bg(theme.tree_selected_bg)
                .fg(theme.tree_selected_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        };
        let list = List::new(items)
            .block(block)
            .highlight_style(highlight)
            .highlight_symbol("\u{25b8} ");
        frame.render_stateful_widget(list, *share, &mut list_state);
    }

    let choice = match state.highlighted_target() {
        Some((conn, target)) => {
            let (level, name) = state.describe_target(&conn, &target);
            let place = if target.is_connection() {
                format!("connection {conn}")
            } else {
                format!("{level} {name} of {conn}")
            };
            vec![
                Span::styled(" Enter: ", Style::default().fg(theme.accent)),
                Span::styled(place, Style::default().fg(theme.topbar_fg)),
                Span::styled(
                    format!("  \u{2192} write {}", state.naming_example(&conn, &target)),
                    Style::default().fg(theme.dim),
                ),
            ]
        }
        None => vec![Span::raw("")],
    };
    let keys = if picker.filtering {
        " type to filter   Enter: done   Esc: clear"
    } else {
        " h/l: column   j/k: move   /: filter   Esc: close"
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(choice),
            Line::from(Span::styled(keys, Style::default().fg(theme.dim))),
        ]),
        footer,
    );
}
