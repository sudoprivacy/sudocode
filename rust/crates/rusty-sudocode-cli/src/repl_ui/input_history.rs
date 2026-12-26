//! History navigation is an editor policy, applied against the event-time
//! value/cursor before the next queued key. It must not depend on a render
//! snapshot or a deferred imperative cursor request from the parent component.

use super::{DequeueFn, PendingItem};
use crate::render::wake::{OnInput, ReadOnInput};
use iocraft::prelude::{KeyCode, KeyEvent, KeyModifiers, State, TerminalEvent, TextInputEdit};
use std::sync::{Arc, Mutex};

pub(super) fn append(history: &mut Vec<String>, text: &str) {
    let text = text.trim();
    if !text.is_empty() && history.last().is_none_or(|last| last != text) {
        history.push(text.to_owned());
    }
}

pub(super) struct InputHistory {
    pub history: State<Vec<String>>,
    pub selected: State<Option<usize>>,
    pub saved_input: State<String>,
    pub dequeue: Option<ReadOnInput<DequeueFn>>,
    pub pending: Arc<Mutex<Vec<PendingItem>>>,
}

impl InputHistory {
    pub fn edit(
        &mut self,
        event: &TerminalEvent,
        current: &str,
        cursor: usize,
    ) -> Option<TextInputEdit> {
        let TerminalEvent::Key(KeyEvent {
            code, modifiers, ..
        }) = event
        else {
            return None;
        };
        match code {
            KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.selected.set(None);
                Some(at_end(String::new()))
            }
            KeyCode::Up => {
                if let Some(selected) = self.selected.get() {
                    let history = self.history.read();
                    if history.is_empty() {
                        return None;
                    }
                    let previous = selected.saturating_sub(1).min(history.len() - 1);
                    let value = history[previous].clone();
                    self.selected.set(Some(previous));
                    return Some(at_end(value));
                }
                if current.is_empty() {
                    // A history-only key stays local. Consult the engine only
                    // for a visible queued human input; release the projection
                    // lock before waiting for its authoritative recall receipt.
                    let queued = self.pending.lock().is_ok_and(|pending| {
                        pending.iter().any(|item| {
                            matches!(
                                item,
                                PendingItem::Input {
                                    is_human: true,
                                    delivery: engine_events::InputDelivery::Queue,
                                    ..
                                }
                            )
                        })
                    });
                    if queued {
                        let on_input = OnInput::event(event);
                        if let Some(value) = self
                            .dequeue
                            .as_ref()
                            .and_then(|hook| hook.read(&on_input)())
                        {
                            // InputState removes exactly the recalled IDs. An
                            // ACP image that cannot enter a text draft stays queued.
                            return Some(at_end(value));
                        }
                    }
                }
                // Logical lines are delimited by a real newline, not wrapping.
                // Other lines retain TextInput's normal vertical navigation.
                if current[..cursor].contains('\n') {
                    return None;
                }
                if cursor != 0 {
                    return Some(TextInputEdit {
                        value: current.to_owned(),
                        cursor_offset: 0,
                    });
                }
                let history = self.history.read();
                let last = history.len().checked_sub(1)?;
                let value = history[last].clone();
                self.saved_input.set(current.to_owned());
                self.selected.set(Some(last));
                Some(at_end(value))
            }
            KeyCode::Down => {
                if let Some(selected) = self.selected.get() {
                    let history = self.history.read();
                    if selected + 1 < history.len() {
                        let value = history[selected + 1].clone();
                        self.selected.set(Some(selected + 1));
                        return Some(at_end(value));
                    }
                    self.selected.set(None);
                    return Some(at_end(self.saved_input.read().clone()));
                }
                if cursor < current.len() && !current[cursor..].contains('\n') {
                    return Some(at_end(current.to_owned()));
                }
                None
            }
            _ => None,
        }
    }
}

fn at_end(value: String) -> TextInputEdit {
    TextInputEdit {
        cursor_offset: value.len(),
        value,
    }
}
