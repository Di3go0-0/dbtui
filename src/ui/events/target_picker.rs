//! Keys of the picker of where a script runs.

use super::*;
use crate::keybindings::Context;

pub(super) fn handle_target_picker(state: &mut AppState, key: KeyEvent) -> Action {
    let Some(picker) = state.dialogs.target_picker.as_mut() else {
        state.overlay = None;
        return Action::Render;
    };
    if picker.filtering {
        match key.code {
            KeyCode::Esc => state.clear_target_filter(),
            KeyCode::Enter => picker.filtering = false,
            KeyCode::Backspace => state.edit_target_filter(|f| {
                f.pop();
            }),
            KeyCode::Down => state.move_target_cursor(true),
            KeyCode::Up => state.move_target_cursor(false),
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                state.edit_target_filter(|f| f.push(c));
            }
            _ => {}
        }
        return Action::Render;
    }

    let bound = |action: &str| state.bindings.matches(Context::Overlay, action, &key);
    if bound("nav_down") {
        state.move_target_cursor(true);
    } else if bound("nav_up") {
        state.move_target_cursor(false);
    } else if bound("nav_left") {
        state.focus_target_column(false);
    } else if bound("nav_right") {
        state.focus_target_column(true);
        // Whatever the column needs to have something to show.
        return Action::LoadTargetColumn;
    } else if bound("filter") {
        if let Some(picker) = state.dialogs.target_picker.as_mut() {
            picker.filtering = true;
        }
    } else if bound("confirm") {
        if let Some((conn_name, target)) = state.highlighted_target() {
            state.overlay = None;
            state.dialogs.target_picker = None;
            return Action::SetScriptTarget { conn_name, target };
        }
    } else if bound("close") {
        let filtered = state
            .dialogs
            .target_picker
            .as_ref()
            .is_some_and(|p| !p.filter.is_empty());
        if filtered {
            state.clear_target_filter();
        } else {
            state.overlay = None;
            state.dialogs.target_picker = None;
        }
    } else {
        return Action::None;
    }
    Action::Render
}
