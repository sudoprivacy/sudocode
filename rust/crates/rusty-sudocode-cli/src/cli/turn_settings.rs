//! Settings commands while a turn is running. The turn holds the session for
//! its whole length, so a picker opened during it reads a snapshot taken before
//! the turn started, and the choice applies when the turn ends: the running
//! turn keeps its model and effort.

use std::sync::{Arc, Mutex, PoisonError};

use commands::SlashCommand;
use engine_host::EffortResolver;

use crate::render::{theme, TextRole, RESET};
use crate::repl_ui::{OutputSender, QuestionOptionView, QuestionPromptView, UiCommandSender};
use crate::{show_slash_selection, LiveCli, SlashSelectionHandler};

/// What the settings pickers show during a turn, taken by the runner when the
/// turn starts. Settings change only between turns, so it stays accurate.
#[derive(Clone, Default)]
pub(crate) struct SettingsView {
    model: String,
    models: Vec<String>,
    effort_preference: Option<String>,
    effort_effective: Option<String>,
    /// Effort levels for any model, without the session the turn holds.
    effort_resolver: Option<EffortResolver>,
}

impl SettingsView {
    /// Taken under the session, before a turn starts.
    pub(crate) fn capture(cli: &LiveCli) -> Self {
        let (effort_preference, effort_effective) = cli.lifecycle.current_effort();
        Self {
            model: cli.lifecycle.current_model(),
            models: cli.lifecycle.known_models(),
            effort_preference,
            effort_effective,
            effort_resolver: Some(cli.lifecycle.effort_resolver()),
        }
    }

    /// The resolved model and the effort levels it accepts; none when the
    /// model has no levels or cannot be resolved.
    fn effort_options(&self, model: &str) -> (String, Vec<String>) {
        self.effort_resolver
            .as_ref()
            .and_then(|resolve| resolve(model).ok())
            .unwrap_or_else(|| (model.to_string(), Vec::new()))
    }
}

/// Settings chosen during a turn, applied when it ends.
#[derive(Debug, Default)]
pub(crate) struct PendingSettings {
    model: Option<String>,
    effort: Option<String>,
}

pub(crate) type SharedPendingSettings = Arc<Mutex<PendingSettings>>;
pub(crate) type SharedSettingsView = Arc<Mutex<SettingsView>>;

/// Run `/model` or `/effort` while a turn is in progress. Returns the picker
/// that takes the answer, when one opened.
pub(crate) fn handle_during_turn(
    command: &SlashCommand,
    view: &SettingsView,
    pending: &SharedPendingSettings,
    ui: &UiCommandSender,
    out: &OutputSender,
) -> Option<SlashSelectionHandler> {
    // A choice already made during this turn is what applies next.
    let (next_model, next_effort) = {
        let pending = pending.lock().unwrap_or_else(PoisonError::into_inner);
        (
            pending.model.clone().unwrap_or_else(|| view.model.clone()),
            pending
                .effort
                .clone()
                .or_else(|| view.effort_preference.clone()),
        )
    };
    match command {
        SlashCommand::Model { model: Some(model) } => {
            record_model(pending, out, model.clone());
            None
        }
        SlashCommand::Model { model: None } => {
            let view = view.clone();
            let pending = Arc::clone(pending);
            let effort_ui = ui.clone();
            Some(show_slash_selection(
                ui,
                model_question(&view.models, &next_model),
                move |model, _, out| {
                    let (resolved, levels) = view.effort_options(&model);
                    if levels.is_empty() {
                        record_model(&pending, out, model);
                        return None;
                    }
                    // As when idle, the model is staged until its effort is
                    // confirmed, so Escape here leaves both as they were.
                    Some(show_slash_selection(
                        &effort_ui,
                        effort_question(
                            &resolved,
                            view.effort_effective.as_deref(),
                            next_effort.as_deref(),
                            &levels,
                            true,
                        ),
                        move |level, _, out| {
                            out.println(&note(&format!(
                                "Model switches to {model} and effort to {level} after this turn."
                            )));
                            let mut pending =
                                pending.lock().unwrap_or_else(PoisonError::into_inner);
                            pending.model = Some(model);
                            pending.effort = Some(level);
                            None
                        },
                    ))
                },
            ))
        }
        SlashCommand::Effort { level: Some(level) } => {
            record_effort(pending, out, level.clone());
            None
        }
        SlashCommand::Effort { level: None } => {
            let (resolved, levels) = view.effort_options(&next_model);
            if levels.is_empty() {
                out.println(&format_effort_line(
                    view.effort_preference.as_deref(),
                    view.effort_effective.as_deref(),
                ));
                return None;
            }
            let pending = Arc::clone(pending);
            Some(show_slash_selection(
                ui,
                effort_question(
                    &resolved,
                    view.effort_effective.as_deref(),
                    next_effort.as_deref(),
                    &levels,
                    false,
                ),
                move |level, _, out| {
                    record_effort(&pending, out, level);
                    None
                },
            ))
        }
        _ => None,
    }
}

/// Apply the settings chosen during the turn that just ended, through the same
/// paths as `/model <name>` and `/effort <level>` typed when idle.
pub(crate) fn apply_pending(
    pending: &SharedPendingSettings,
    cli: &Arc<Mutex<LiveCli>>,
    ui: &UiCommandSender,
    out: &OutputSender,
) {
    let PendingSettings { model, effort } =
        std::mem::take(&mut *pending.lock().unwrap_or_else(PoisonError::into_inner));
    if let Some(model) = model {
        crate::run_session_command(cli, SlashCommand::Model { model: Some(model) }, ui, out);
    }
    if let Some(level) = effort {
        crate::run_session_command(cli, SlashCommand::Effort { level: Some(level) }, ui, out);
    }
}

fn record_model(pending: &SharedPendingSettings, out: &OutputSender, model: String) {
    out.println(&note(&format!(
        "Model switches to {model} after this turn."
    )));
    pending.lock().unwrap_or_else(PoisonError::into_inner).model = Some(model);
}

fn record_effort(pending: &SharedPendingSettings, out: &OutputSender, level: String) {
    out.println(&note(&format!(
        "Effort switches to {level} after this turn."
    )));
    pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .effort = Some(level);
}

fn note(text: &str) -> String {
    format!("{}{text}{RESET}", theme().fg_seq(TextRole::Secondary))
}

/// The model picker, idle or during a turn.
pub(crate) fn model_question(models: &[String], current: &str) -> QuestionPromptView {
    let options = models
        .iter()
        .map(|model| QuestionOptionView {
            label: model.clone(),
            value: model.clone(),
            description: None,
            recommended: model == current,
            is_navigable: false,
        })
        .collect();
    QuestionPromptView {
        presentation: runtime::QuestionPresentation::Question,
        title: Some("Model".to_string()),
        description: Some(format!("Current: {current}").into()),
        index: 0,
        total: 1,
        prompt: "Select model".to_string(),
        options,
        allow_custom_input: true,
        custom_input_hint: Some("or type a model name".to_string()),
        force_fuzzy_select: false,
        back_value: None,
        initial_value: None,
        multi_select: false,
    }
}

/// The effort picker for `model`, idle or during a turn. `is_second_step` when
/// it follows the model picker.
pub(crate) fn effort_question(
    model: &str,
    effective: Option<&str>,
    preference: Option<&str>,
    levels: &[String],
    is_second_step: bool,
) -> QuestionPromptView {
    let options = std::iter::once("auto")
        .chain(levels.iter().map(String::as_str))
        .map(|level| QuestionOptionView {
            label: level.to_string(),
            value: level.to_string(),
            description: (level == "max").then(|| "Current session only".to_string()),
            recommended: preference.unwrap_or("auto") == level,
            is_navigable: false,
        })
        .collect();
    QuestionPromptView {
        presentation: runtime::QuestionPresentation::Question,
        title: Some("Reasoning effort".to_string()),
        description: Some(
            format!("Model: {model} · Current: {}", effective.unwrap_or("auto")).into(),
        ),
        index: usize::from(is_second_step),
        total: if is_second_step { 2 } else { 1 },
        prompt: "Select effort".to_string(),
        options,
        allow_custom_input: false,
        custom_input_hint: None,
        force_fuzzy_select: true,
        back_value: None,
        initial_value: None,
        multi_select: false,
    }
}

/// The `/effort` report line.
pub(crate) fn format_effort_line(preference: Option<&str>, effective: Option<&str>) -> String {
    let scope = if preference == Some("max") {
        " (this session only)"
    } else {
        ""
    };
    format!(
        "Effort: {} · Effective: {}{scope}",
        preference.unwrap_or("auto"),
        effective.unwrap_or("model default")
    )
}
