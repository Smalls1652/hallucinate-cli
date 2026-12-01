//! Keyboard, mouse, editor, and response-task interaction.

use std::{
    io::{self, Write},
    time::Duration,
};

#[cfg(not(target_os = "macos"))]
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use hallucinate_agent::{
    agent::{prompt_templates::expand_prompt_template, skills::append_skill_blocks},
    ai::types::{Message, UserMessage},
    config::SessionTitleGenerationMode,
};
use ratatui::crossterm::{
    self,
    event::{MouseButton, MouseEventKind},
};

use super::{AgentRunCompletion, AutocompleteItem, ChatSelection, InteractiveTui};
use crate::{
    alt_screen::{Message as TuiMessage, MessageRole},
    input::{InputEvent, parse_event},
    keys::Key,
};

#[derive(Debug, PartialEq, Eq)]
enum Submission {
    HandledCommand,
    AcceptedTurn,
    Rejected,
}

impl InteractiveTui {
    /// Clear the current chat selection state.
    fn clear_chat_selection(&mut self) {
        self.chat_selection = None;
        self.selected_text.clear();
    }

    /// Return the largest scroll offset represented by the rendered viewport.
    fn transcript_scroll_limit(&self) -> usize {
        self.transcript_layout_cache
            .line_count()
            .saturating_sub(usize::from(self.transcript_area.height))
    }

    /// Map a mouse column/row to a transcript coordinate, or `None` if the
    /// point lies outside the transcript area.
    fn chat_point(
        &self,
        column: u16,
        row: u16,
    ) -> Option<(u16, u16)> {
        let area = self.transcript_area;
        let right = area.x.saturating_add(area.width);
        let bottom = area.y.saturating_add(area.height);

        if column >= area.x && column < right && row >= area.y && row < bottom {
            Some((column, row))
        } else {
            None
        }
    }

    /// Update the pointer only when the mouse crosses a clickable link
    /// boundary.
    pub(super) fn refresh_link_pointer(&mut self) -> io::Result<()> {
        let is_link = self.mouse_position.is_some_and(|(column, row)| {
            if self.model_picker.is_some()
                || self.session_picker.is_some()
                || self.prompt_picker.is_some()
                || self.skill_picker.is_some()
                || self.transcript_message_picker.is_some()
                || self.clear_sessions_confirmation.is_some()
                || self.chat_point(column, row).is_none()
            {
                return false;
            }

            let scroll = self.transcript.scroll_position(
                self.transcript_layout_cache.line_count(),
                usize::from(self.transcript_area.height),
            );

            self.transcript_layout_cache
                .link_at(column, row, self.transcript_area, usize::from(scroll))
                .is_some()
        });

        if is_link != self.hovering_link {
            set_link_pointer(&mut io::stdout(), is_link)?;
            self.hovering_link = is_link;
        }

        Ok(())
    }

    /// Copy transcript text to the host clipboard.
    pub(super) fn copy_transcript_message(
        &mut self,
        text: &str,
    ) {
        if text.is_empty() {
            self.show_notice("Nothing to copy");

            return;
        }

        if copy_to_clipboard(text).is_ok() {
            self.show_notice("Copied message to clipboard");
        } else {
            self.show_notice("Could not copy message");
        }
    }

    /// Copy the currently selected transcript text to the host clipboard.
    pub(super) fn copy_chat_selection(&mut self) {
        if self.selected_text.is_empty() {
            self.show_notice("Nothing selected");

            return;
        }

        if copy_to_clipboard(&self.selected_text).is_ok() {
            self.show_notice("Copied selection to clipboard");
        } else {
            self.show_notice("Could not copy selection");
        }
    }

    /// Refresh slash-command completions for the current editor contents.
    pub(super) fn refresh_autocomplete(&mut self) {
        let input = self.editor.content().trim_start();

        let Some(prefix) = input.strip_prefix('/') else {
            self.autocomplete_items.clear();
            self.autocomplete_index = 0;

            return;
        };

        // Only complete the command name. Arguments have their own syntax and
        // should continue to be edited normally.
        if prefix.chars().any(char::is_whitespace) {
            self.autocomplete_items.clear();
            self.autocomplete_index = 0;

            return;
        }

        let prefix = prefix.to_ascii_lowercase();
        let mut items = Vec::new();

        for command in crate::slash_commands::BUILTIN_COMMANDS {
            if command.name.starts_with(&prefix) {
                items.push(AutocompleteItem {
                    value: command.name.to_string(),
                    description: command.description.to_string(),
                });
            }
        }

        for template in &self.prompt_templates {
            if template.name.to_ascii_lowercase().starts_with(&prefix)
                && !items.iter().any(|item| item.value == template.name)
            {
                items.push(AutocompleteItem {
                    value: template.name.clone(),
                    description: template.description.clone(),
                });
            }
        }

        items.sort_by(|left, right| left.value.cmp(&right.value));

        self.autocomplete_items = items;
        self.autocomplete_index = self
            .autocomplete_index
            .min(self.autocomplete_items.len().saturating_sub(1));
    }

    /// Insert the selected completion into the editor.
    fn accept_autocomplete(&mut self) {
        let Some(item) = self.autocomplete_items.get(self.autocomplete_index) else {
            return;
        };

        self.editor.set_content(format!("/{}", item.value));

        self.refresh_autocomplete();
    }

    /// Toggle whether completed tool results display their full available
    /// output or a compact one-line preview.
    fn toggle_full_tool_output(&mut self) {
        self.show_full_tool_output = !self.show_full_tool_output;

        self.clear_chat_selection();

        self.render_state.transcript = true;

        self.show_notice(if self.show_full_tool_output {
            "Showing full tool output."
        } else {
            "Showing compact tool output."
        });
    }

    /// Handle user input.
    pub(super) fn handle_input(
        &mut self,
        timeout: Duration,
    ) -> Result<bool, anyhow::Error> {
        // Polling is event-driven from the renderer's perspective: this may
        // block for a full notice lifetime while idle, and only uses a short
        // bound while an agent stream needs draining.
        if crossterm::event::poll(timeout)? {
            return self.handle_input_event(parse_event(crossterm::event::read()?));
        }

        Ok(false)
    }

    fn handle_input_event(
        &mut self,
        input_event: InputEvent,
    ) -> Result<bool, anyhow::Error> {
        let is_transcript_scroll = self.model_picker.is_none()
            && self.session_picker.is_none()
            && self.prompt_picker.is_none()
            && self.skill_picker.is_none()
            && self.transcript_message_picker.is_none()
            && self.clear_sessions_confirmation.is_none()
            && matches!(
                &input_event,
                crate::input::InputEvent::Mouse(mouse)
                    if matches!(
                        mouse.kind,
                        crossterm::event::MouseEventKind::ScrollUp
                            | crossterm::event::MouseEventKind::ScrollDown
                    )
            );

        if let crate::input::InputEvent::Mouse(mouse) = &input_event {
            self.mouse_position = Some((mouse.column, mouse.row));

            if matches!(mouse.kind, crossterm::event::MouseEventKind::Moved) {
                self.refresh_link_pointer()?;
                return Ok(false);
            }
        } else if matches!(&input_event, crate::input::InputEvent::FocusLost) {
            self.mouse_position = None;
            self.refresh_link_pointer()?;
        }

        // Trackpad momentum can queue a large number of wheel events at
        // a transcript boundary. Those no-op events must be drained
        // without scheduling full terminal redraws, or the visible
        // viewport appears to lock until the queue empties.
        if !is_transcript_scroll {
            self.render_state.mark_all();
        }

        // The skill picker captures all keys, including Esc during a turn,
        // and all mouse input. Resize and focus events still fall through.
        if let Some(picker) = self.skill_picker.as_mut() {
            match input_event {
                InputEvent::Key(key) => {
                    self.handle_skill_picker_key(key);
                    return Ok(false);
                },

                InputEvent::Mouse(mouse) => {
                    match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            picker.selected = picker.selected.saturating_sub(3);
                        },

                        MouseEventKind::ScrollDown => {
                            picker.selected = (picker.selected + 3)
                                .min(picker.filtered_indices.len().saturating_sub(1));
                        },

                        _ => {},
                    }

                    return Ok(false);
                },

                InputEvent::Paste(_) => return Ok(false),

                _ => {},
            }
        }

        // Esc cancels the active agent task instead of being passed to the
        // editor. Keep the editor contents intact so a draft can be sent
        // after the response has stopped; when idle, Esc retains its
        // normal editor-cancel behavior below.
        if matches!(
            &input_event,
            crate::input::InputEvent::Key(Key {
                code: crossterm::event::KeyCode::Esc,
                ..
            })
        ) && self.agent_cancellation.is_some()
        {
            self.cancel_running_response();

            return Ok(false);
        }

        let cancel_edit = matches!(
            &input_event,
            crate::input::InputEvent::Key(Key {
                code: crossterm::event::KeyCode::Esc,
                ..
            })
        );

        match &input_event {
            crate::input::InputEvent::Resize(width, height) => {
                // Ratatui recalculates its viewport on the next draw; read
                // both dimensions so resize events are not discarded.
                let _ = (width, height);
                self.clear_chat_selection();
                self.terminal.autoresize()?;
                self.mouse_position = None;
                self.refresh_link_pointer()?;

                return Ok(false);
            },

            crate::input::InputEvent::Mouse(mouse) => {
                if let Some(picker) = self.model_picker.as_mut() {
                    match mouse.kind {
                        crossterm::event::MouseEventKind::ScrollUp => {
                            picker.selected = picker.selected.saturating_sub(3);
                        },

                        crossterm::event::MouseEventKind::ScrollDown => {
                            picker.selected = (picker.selected + 3)
                                .min(picker.filtered_indices.len().saturating_sub(1));
                        },

                        _ => {},
                    }

                    return Ok(false);
                }

                if let Some(picker) = self.session_picker.as_mut() {
                    match mouse.kind {
                        crossterm::event::MouseEventKind::ScrollUp => {
                            picker.selected = picker.selected.saturating_sub(3);
                        },

                        crossterm::event::MouseEventKind::ScrollDown => {
                            picker.selected = (picker.selected + 3)
                                .min(picker.filtered_indices.len().saturating_sub(1));
                        },

                        _ => {},
                    }

                    return Ok(false);
                }

                if let Some(picker) = self.prompt_picker.as_mut() {
                    match mouse.kind {
                        crossterm::event::MouseEventKind::ScrollUp => {
                            picker.selected = picker.selected.saturating_sub(3);
                        },

                        crossterm::event::MouseEventKind::ScrollDown => {
                            picker.selected = (picker.selected + 3)
                                .min(picker.filtered_indices.len().saturating_sub(1));
                        },

                        _ => {},
                    }

                    return Ok(false);
                }

                if let Some(picker) = self.transcript_message_picker.as_mut() {
                    match mouse.kind {
                        crossterm::event::MouseEventKind::ScrollUp => {
                            picker.selected = picker.selected.saturating_sub(3);
                        },

                        crossterm::event::MouseEventKind::ScrollDown => {
                            picker.selected =
                                (picker.selected + 3).min(picker.rows.len().saturating_sub(1));
                        },

                        _ => {},
                    }

                    return Ok(false);
                }

                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let Some(point) = self.chat_point(mouse.column, mouse.row) {
                            self.chat_selection = Some(ChatSelection {
                                anchor: point,
                                focus: point,
                            });

                            self.selected_text.clear();
                        } else {
                            self.clear_chat_selection();
                        }
                    },

                    MouseEventKind::Drag(MouseButton::Left) => {
                        if let Some(point) = self.chat_point(mouse.column, mouse.row)
                            && let Some(selection) = self.chat_selection.as_mut()
                        {
                            selection.focus = point;
                        }
                    },

                    MouseEventKind::Up(MouseButton::Left) => {
                        if let Some(point) = self.chat_point(mouse.column, mouse.row)
                            && let Some(selection) = self.chat_selection.as_mut()
                        {
                            selection.focus = point;
                        }

                        if self
                            .chat_selection
                            .is_some_and(|selection| !selection.has_range())
                        {
                            self.clear_chat_selection();

                            if self.chat_point(mouse.column, mouse.row).is_some() {
                                let scroll = self.transcript.scroll_position(
                                    self.transcript_layout_cache.line_count(),
                                    usize::from(self.transcript_area.height),
                                );

                                if let Some(url) = self.transcript_layout_cache.link_at(
                                    mouse.column,
                                    mouse.row,
                                    self.transcript_area,
                                    usize::from(scroll),
                                ) {
                                    if let Err(error) = open_link(url) {
                                        self.show_notice(format!("Could not open link: {error}"));
                                    }
                                }
                            }
                        } else {
                            // Terminal.app and some other macOS terminals
                            // consume Cmd+C instead of forwarding it once
                            // mouse reporting is enabled. Copy on release
                            // so the constrained application selection
                            // still reaches the host clipboard.
                            #[cfg(target_os = "macos")]
                            {
                                self.copy_selection_on_render = true;
                            }
                        }
                    },

                    MouseEventKind::ScrollUp => {
                        let selection_cleared = self.chat_selection.is_some();
                        self.clear_chat_selection();

                        let scroll_limit = self.transcript_scroll_limit();
                        let scroll_changed = self.transcript.scroll_up(3, scroll_limit);

                        if selection_cleared || scroll_changed {
                            self.render_state.transcript = true;
                            self.render_state.selection = true;
                        }
                    },

                    MouseEventKind::ScrollDown => {
                        let selection_cleared = self.chat_selection.is_some();
                        self.clear_chat_selection();
                        let scroll_changed = self.transcript.scroll_down(3);

                        if selection_cleared || scroll_changed {
                            self.render_state.transcript = true;
                            self.render_state.selection = true;
                        }
                    },

                    _ => {},
                }

                return Ok(false);
            },

            _ => {},
        }

        // The model picker owns keyboard input while it is open. This
        // prevents arrows and Enter from moving/submitting the editor.
        if self.model_picker.is_some()
            || self.session_picker.is_some()
            || self.prompt_picker.is_some()
            || self.transcript_message_picker.is_some()
            || self.clear_sessions_confirmation.is_some()
        {
            if let crate::input::InputEvent::Key(key) = input_event {
                if self.clear_sessions_confirmation.is_some() {
                    match key.code {
                        crossterm::event::KeyCode::Enter
                        | crossterm::event::KeyCode::Char('y')
                        | crossterm::event::KeyCode::Char('Y') => {
                            self.handle_clear_sessions_confirmation(true)?;
                        },

                        crossterm::event::KeyCode::Esc
                        | crossterm::event::KeyCode::Char('n')
                        | crossterm::event::KeyCode::Char('N') => {
                            self.handle_clear_sessions_confirmation(false)?;
                        },

                        _ => {},
                    }
                } else if self.model_picker.is_some() {
                    self.handle_model_picker_key(key)?;
                } else if self.session_picker.is_some() {
                    self.handle_session_picker_key(key)?;
                } else if self.transcript_message_picker.is_some() {
                    self.handle_transcript_message_picker_key(key);
                } else {
                    self.handle_prompt_picker_key(key)?;
                }
            }

            return Ok(false);
        }

        // Handle key events.
        if let crate::input::InputEvent::Key(key) = input_event {
            // Tab accepts the selected slash-command completion. Enter
            // uses the completion on submission without rewriting the
            // draft first: a rejected turn must leave the draft intact.
            if !key.ctrl
                && !key.alt
                && matches!(key.code, crossterm::event::KeyCode::Tab)
                && !self.autocomplete_items.is_empty()
            {
                self.accept_autocomplete();

                return Ok(false);
            }

            if !key.shift
                && !key.alt
                && matches!(key.code, crossterm::event::KeyCode::Enter)
                && let Some(item) = self.autocomplete_items.get(self.autocomplete_index)
            {
                let completion = format!("/{}", item.value);
                self.submit_editor(Some(&completion));
                return Ok(false);
            }

            if !self.autocomplete_items.is_empty()
                && matches!(key.code, crossterm::event::KeyCode::Up)
            {
                self.autocomplete_index = self.autocomplete_index.saturating_sub(1);

                return Ok(false);
            }

            if !self.autocomplete_items.is_empty()
                && matches!(key.code, crossterm::event::KeyCode::Down)
            {
                self.autocomplete_index = (self.autocomplete_index + 1)
                    .min(self.autocomplete_items.len().saturating_sub(1));

                return Ok(false);
            }

            // Toggle tool output. (Alt + O)
            if key.alt && (key.matches('o') || key.matches('O')) {
                self.toggle_full_tool_output();

                return Ok(false);
            }

            // Create a new session. (Shift + Alt + N)
            if key.shift && key.alt && (key.matches('n') || key.matches('N')) {
                if let Err(error) = self.create_empty_session(None, false) {
                    self.show_notice(format!("Failed to create session: {error}"));
                }

                return Ok(false);
            }

            // Alt+S opens skill attachments without disturbing the draft.
            if key.alt && !key.ctrl && (key.matches('s') || key.matches('S')) {
                self.open_skill_picker();

                return Ok(false);
            }

            // Show prompt picker. (Alt + P)
            if key.alt && (key.matches('p') || key.matches('P')) {
                self.open_prompt_picker();

                return Ok(false);
            }

            // Show session picker. (Alt + R)
            if key.alt && (key.matches('r') || key.matches('R')) {
                self.open_session_picker();

                return Ok(false);
            }

            // Show model picker. (Alt + M)
            if key.alt && (key.matches('m') || key.matches('M')) {
                self.open_model_picker();

                return Ok(false);
            }

            // Toggle thinking output. (Alt + T)
            if key.alt && (key.matches('t') || key.matches('T')) {
                self.set_show_thinking(!self.show_thinking);

                return Ok(false);
            }

            // Do not reserve printable characters for global
            // shortcuts: doing so made it impossible to type words
            // containing `q`, `/`, `j`, or `k` into the editor.
            if (key.ctrl || key.super_key) && (key.matches('c') || key.matches('C')) {
                if self.chat_selection.is_some_and(ChatSelection::has_range) {
                    self.copy_chat_selection();

                    return Ok(false);
                }

                // Ctrl+C can interrupt an active response, but never
                // quits the application. Cmd+C is copy-only on macOS.
                if key.ctrl
                    && let Some(cancellation) = &self.agent_cancellation
                {
                    cancellation.cancel();
                }

                return Ok(false);
            }

            if self.chat_selection.is_some() {
                self.clear_chat_selection();
            }

            if key.alt && key.matches('k') && !self.message_history.is_empty() {
                self.history_index = self
                    .history_index
                    .saturating_sub(1)
                    .min(self.message_history.len());

                if self.history_index < self.message_history.len() {
                    self.editor
                        .set_content(self.message_history[self.history_index].clone());

                    self.refresh_autocomplete();
                }

                return Ok(false);
            }

            if matches!(key.code, crossterm::event::KeyCode::Up) && !self.editor.is_multiline() {
                self.clear_chat_selection();
                let scroll_limit = self.transcript_scroll_limit();
                self.transcript.scroll_up(3, scroll_limit);

                return Ok(false);
            }

            if matches!(key.code, crossterm::event::KeyCode::Down) && !self.editor.is_multiline() {
                self.clear_chat_selection();
                self.transcript.scroll_down(3);

                return Ok(false);
            }

            if key.ctrl && matches!(key.code, crossterm::event::KeyCode::End) {
                self.clear_chat_selection();
                self.transcript.follow();

                return Ok(false);
            }

            if key.alt && key.matches('j') && !self.message_history.is_empty() {
                self.history_index = (self.history_index + 1).min(self.message_history.len());

                if self.history_index < self.message_history.len() {
                    self.editor
                        .set_content(self.message_history[self.history_index].clone());

                    self.refresh_autocomplete();
                }

                return Ok(false);
            }
        }

        // Handle editor input
        if self.editor.handle_event(input_event) {
            if cancel_edit {
                self.editor.set_content("");
            } else {
                self.submit_editor(None);
                return Ok(false);
            }
        }

        self.refresh_autocomplete();

        Ok(false)
    }

    /// Clear the editor only when the command or turn was accepted.
    fn submit_editor(
        &mut self,
        completion: Option<&str>,
    ) {
        let draft = self.editor.content().to_string();
        let content = completion
            .filter(|completion| *completion != draft.trim_start())
            .unwrap_or(&draft);
        if self.send_message(content, &draft) != Submission::Rejected {
            self.editor.set_content("");
        }
        self.refresh_autocomplete();
    }

    fn send_message(
        &mut self,
        content: &str,
        draft: &str,
    ) -> Submission {
        if content.trim().is_empty() {
            return Submission::Rejected;
        }

        if content.trim_start().starts_with('/') {
            match self.handle_command(content) {
                Ok(true) => return Submission::HandledCommand,

                Ok(false) => {},

                Err(error) => {
                    self.show_notice(format!("Command failed: {error}"));

                    return Submission::HandledCommand;
                },
            }
        }

        if self.agent.is_none() {
            self.show_notice("A response is still running; use /stop or wait for it to finish.");

            return Submission::Rejected;
        }

        let expanded_prompt = expand_prompt_template(content, &self.prompt_templates);
        if expanded_prompt.trim().is_empty() {
            return Submission::Rejected;
        }

        let selected_skills: Vec<_> = self
            .skills
            .iter()
            .filter(|skill| self.pending_skill_names.contains(&skill.name))
            .cloned()
            .collect();
        if let Some(name) = self
            .pending_skill_names
            .iter()
            .find(|name| !selected_skills.iter().any(|skill| &skill.name == *name))
        {
            self.show_notice(format!(
                "Selected skill '{name}' is no longer loaded. Reopen /skills to update attachments."
            ));

            return Submission::Rejected;
        }

        let content = match append_skill_blocks(&expanded_prompt, &selected_skills) {
            Ok(content) => content,
            Err(error) => {
                self.show_notice(format!("Could not attach skill: {error}"));
                return Submission::Rejected;
            },
        };

        if self.session_manager.current().is_none() {
            self.show_notice("No current session. Use /new before sending a message.");
            return Submission::Rejected;
        }
        if let Err(error) = self
            .session_manager
            .save_message(&Message::User(UserMessage::new(&content)))
        {
            self.show_notice(format!("Could not save message: {error}"));
            return Submission::Rejected;
        }

        // A cancelled/failed stream may have left a partial assistant card;
        // start the next response in a fresh card.
        self.streaming_message_index = None;
        self.streaming_tool_call_indices.clear();

        // Add user message to transcript
        self.transcript.add_message(TuiMessage {
            role: MessageRole::User,
            content: content.clone(),
            thinking: String::new(),
            tool_calls: Vec::new(),
            timestamp: chrono::Utc::now(),
        });

        let should_generate_title = self.title_generation_pending
            && self
                .session_manager
                .current()
                .is_some_and(|session| session.message_count == 1);

        // Save to history for navigation
        self.message_history.push(draft.to_string());
        self.history_index = self.message_history.len();

        // Move the agent into a task instead of blocking the TUI task. Agent
        // events continue to update the status and tool display while the
        // provider is streaming a response.
        let mut agent = self
            .agent
            .take()
            .expect("an agent must be available before sending a message");
        agent.add_user_message(content);

        self.pending_skill_names.clear();
        self.render_state.mark_all();

        self.agent_cancellation = Some(agent.cancellation());

        if should_generate_title {
            self.title_generation_pending = false;
            let title_completion_tx = self.title_completion_tx.clone();

            let title_content = expanded_prompt;
            let title_settings = self.session_title_settings.clone();

            let settings = self.settings.clone();
            let runtime_overrides = self.runtime_overrides.clone();

            let conversation_model = self.model.clone();

            let generate_title = async move {
                let title_model = resolve_title_model(
                    &title_settings,
                    &settings,
                    &runtime_overrides,
                    &conversation_model,
                )?;

                let provider = hallucinate_agent::config::create_provider(
                    &settings,
                    &runtime_overrides,
                    &title_model,
                )?;

                hallucinate_agent::ai::title::generate_session_title(
                    provider.as_ref(),
                    &title_model,
                    &title_content,
                )
                .await
                .map_err(anyhow::Error::from)
            };

            if self.session_title_settings.generation_mode == SessionTitleGenerationMode::Before {
                self.pending_title_agent = Some(agent);
                self.title_generation_in_progress = true;
                self.render_state.status = true;

                tokio::spawn(async move {
                    let result = generate_title.await.map_err(|error| error.to_string());

                    let _ = title_completion_tx.send(super::SessionTitleCompletion { result });
                });

                return Submission::AcceptedTurn;
            }

            tokio::spawn(async move {
                let result = generate_title.await.map_err(|error| error.to_string());

                let _ = title_completion_tx.send(super::SessionTitleCompletion { result });
            });
        }

        let completion_tx = self.agent_completion_tx.clone();
        tokio::spawn(async move {
            let result = agent
                .run()
                .await
                .map(|_| ())
                .map_err(|error| error.to_string());

            let _ = completion_tx.send(AgentRunCompletion {
                agent,
                result,
                operation: None,
            });
        });

        Submission::AcceptedTurn
    }
}

/// Resolve the model used for a session-title request.
fn resolve_title_model(
    title_settings: &hallucinate_agent::config::SessionTitleSettings,
    settings: &hallucinate_agent::config::Settings,
    runtime_overrides: &hallucinate_agent::config::RuntimeOverrides,
    conversation_model: &hallucinate_agent::ai::types::Model,
) -> Result<hallucinate_agent::ai::types::Model, anyhow::Error> {
    let Some(selector) = &title_settings.model else {
        return Ok(conversation_model.clone());
    };

    hallucinate_agent::config::resolve_model_selector(
        selector,
        settings,
        runtime_overrides.base_url.as_ref(),
    )
    .ok_or_else(|| anyhow::anyhow!("No title-generation model matches '{selector}'"))
}

/// Open a clicked web or email destination with the system handler.
fn open_link(url: &str) -> io::Result<()> {
    if !["https://", "http://", "mailto:"]
        .iter()
        .any(|scheme| url.starts_with(scheme))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "only web and email links can be opened",
        ));
    }
    #[cfg(target_os = "macos")]
    let command = "open";
    #[cfg(target_os = "windows")]
    let command = "explorer";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let command = "xdg-open";

    // Pass the URL as an argument, never through a shell.
    std::process::Command::new(command).arg(url).spawn()?;
    Ok(())
}

/// OSC 22 requests a hand over links and a text cursor elsewhere. Some
/// terminals ignore an empty OSC 22 reset, so use an explicit shape.
pub(super) fn set_link_pointer(
    output: &mut impl Write,
    is_link: bool,
) -> io::Result<()> {
    let shape = if is_link { "pointer" } else { "default" };

    write!(output, "\x1b]22;{shape}\x1b\\")?;

    output.flush()
}

/// Enable mouse reporting so the application can constrain selections to
/// message text instead of allowing the terminal to select UI decorations.
pub(super) fn enable_mouse_capture() -> io::Result<()> {
    crossterm::execute!(io::stdout(), crossterm::event::EnableMouseCapture)
}

/// Copy text to the host clipboard. macOS's native `pbcopy` path is used
/// because some macOS terminal emulators reserve Cmd+C instead of forwarding
/// it to applications using the terminal clipboard protocol.
fn copy_to_clipboard(text: &str) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};

        let mut child = Command::new("pbcopy").stdin(Stdio::piped()).spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "pbcopy stdin unavailable"))?;
        stdin.write_all(text.as_bytes())?;
        drop(stdin);

        let status = child.wait()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other("pbcopy failed"))
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        // OSC 52 is supported by most modern terminal emulators and lets a
        // captured mouse selection behave like a normal terminal selection.
        let encoded = BASE64.encode(text.as_bytes());

        let mut stdout = io::stdout();
        stdout.write_all(format!("\x1b]52;c;{encoded}\x07").as_bytes())?;
        stdout.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf, pin::Pin, time::SystemTime};

    use hallucinate_agent::{
        agent::{
            prompt_templates::{PromptTemplate, PromptTemplateLoadOptions},
            skills::Skill,
            types::AgentConfig,
        },
        ai::{
            provider::{Provider, ProviderError, ProviderResult},
            streaming::AssistantMessageEventStream,
            types::{Api, Context, Model, StreamOptions},
        },
    };
    use hallucinate_session::{SessionManager, manager::SessionCreateOptions};
    use ratatui::{
        Terminal,
        TerminalOptions,
        Viewport,
        backend::CrosstermBackend,
        crossterm::event::{KeyCode, KeyModifiers, MouseEvent, MouseEventKind},
        layout::Rect,
    };

    use super::*;

    struct FailingProvider;

    impl Provider for FailingProvider {
        fn stream(
            &self,
            _model: &Model,
            _context: &Context,
            _options: &StreamOptions,
        ) -> Pin<Box<dyn Future<Output = ProviderResult<AssistantMessageEventStream>> + Send + '_>>
        {
            Box::pin(async { Err(ProviderError::Stream("test provider error".into())) })
        }
    }

    fn headless_tui() -> InteractiveTui {
        let model = Model::new(
            "test",
            "Test",
            Api::OpenaiCompletions,
            "test",
            "http://localhost:0",
            false,
            128_000,
            16_384,
        );

        let mut agent = hallucinate_agent::agent::runtime::Agent::new(
            Box::new(FailingProvider),
            model.clone(),
            AgentConfig::default(),
        );

        let events = agent.subscribe();
        let terminal = Terminal::with_options(
            CrosstermBackend::new(io::stdout()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
            },
        )
        .unwrap();

        let options = PromptTemplateLoadOptions {
            cwd: PathBuf::from("."),
            prompt_paths: Vec::new(),
            include_defaults: false,
        };

        InteractiveTui::with_terminal(
            terminal,
            agent,
            events,
            SessionManager::new(),
            Vec::new(),
            options,
            Vec::new(),
            Vec::new(),
            Default::default(),
            false,
            Default::default(),
            model,
            Vec::new(),
            Default::default(),
            false,
            0,
        )
    }

    fn skill(
        name: &str,
        description: &str,
        base_dir: PathBuf,
    ) -> Skill {
        Skill {
            name: name.into(),
            description: description.into(),
            file_path: base_dir.join(format!("{name}.md")),
            base_dir,
            disable_model_invocation: true,
        }
    }

    fn press(
        tui: &mut InteractiveTui,
        code: KeyCode,
    ) {
        tui.handle_input_event(InputEvent::Key(Key::new(code)))
            .unwrap();
    }

    fn alt_s(tui: &mut InteractiveTui) {
        tui.handle_input_event(InputEvent::Key(Key::with_modifiers(
            KeyCode::Char('s'),
            KeyModifiers::ALT,
        )))
        .unwrap();
    }

    #[test]
    fn skills_picker_keeps_draft_cursor_and_undo_and_commits_in_loaded_order() {
        let mut tui = headless_tui();
        tui.editor.set_content("draft");
        tui.editor.cursor_beginning();
        tui.editor.insert_text("my ");

        alt_s(&mut tui);
        assert!(tui.skill_picker.is_none());
        assert_eq!(tui.notice.as_ref().unwrap().message, "No skills loaded.");
        assert_eq!(tui.editor.content(), "my draft");

        tui.skills = vec![
            skill("alpha", "First", ".".into()),
            skill("beta", "Zebra notes", ".".into()),
        ];
        alt_s(&mut tui);
        press(&mut tui, KeyCode::PageDown);
        press(&mut tui, KeyCode::Char(' '));
        press(&mut tui, KeyCode::Char('A'));
        press(&mut tui, KeyCode::Home);
        press(&mut tui, KeyCode::Char(' '));
        press(&mut tui, KeyCode::Backspace);
        press(&mut tui, KeyCode::Char('Z'));
        assert_eq!(tui.skill_picker.as_ref().unwrap().filtered_indices, [1]);

        press(&mut tui, KeyCode::Char('!'));
        press(&mut tui, KeyCode::End);
        press(&mut tui, KeyCode::Char(' '));
        assert!(
            tui.skill_picker
                .as_ref()
                .unwrap()
                .filtered_indices
                .is_empty()
        );

        press(&mut tui, KeyCode::Enter);
        assert_eq!(tui.pending_skill_names, ["alpha", "beta"]);
        assert_eq!(tui.editor.content(), "my draft");

        tui.editor.insert_text("saved ");
        assert_eq!(tui.editor.content(), "my saved draft");

        tui.editor.undo();
        tui.editor.undo();
        assert_eq!(tui.editor.content(), "draft");

        alt_s(&mut tui);
        tui.handle_input_event(InputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
        assert_eq!(tui.skill_picker.as_ref().unwrap().selected, 1);

        press(&mut tui, KeyCode::Char(' '));
        tui.agent_cancellation = Some(tui.agent.as_ref().unwrap().cancellation());
        press(&mut tui, KeyCode::Esc);
        assert_eq!(tui.pending_skill_names, ["alpha", "beta"]);
        assert_ne!(
            tui.notice.as_ref().unwrap().message,
            "Cancelling the running response."
        );

        alt_s(&mut tui);
        tui.handle_input_event(InputEvent::Key(Key::with_modifiers(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )))
        .unwrap();
        assert_eq!(
            tui.notice.as_ref().unwrap().message,
            "Cancelling the running response."
        );

        press(&mut tui, KeyCode::Char(' '));
        press(&mut tui, KeyCode::Down);
        press(&mut tui, KeyCode::Char(' '));
        press(&mut tui, KeyCode::Enter);
        assert!(tui.pending_skill_names.is_empty());
    }

    #[test]
    fn skills_command_consumes_command_only_and_legacy_autocomplete_is_gone() {
        let mut tui = headless_tui();
        tui.skills = vec![skill("alpha", "First", ".".into())];
        tui.pending_skill_names = vec!["alpha".into()];
        tui.editor.set_content("/skills extra");

        press(&mut tui, KeyCode::Enter);
        assert!(tui.skill_picker.is_none());
        assert_eq!(tui.notice.as_ref().unwrap().message, "Usage: /skills");
        assert_eq!(tui.editor.content(), "");
        assert_eq!(tui.pending_skill_names, ["alpha"]);

        tui.editor.set_content("/skill:");
        tui.refresh_autocomplete();
        assert!(tui.autocomplete_items.is_empty());

        tui.editor.set_content("/skill");
        tui.refresh_autocomplete();
        assert_eq!(tui.autocomplete_items[0].value, "skills");

        press(&mut tui, KeyCode::Enter);
        assert!(tui.skill_picker.is_some());
        assert_eq!(tui.editor.content(), "");
    }

    #[tokio::test]
    async fn submit_retries_then_saves_and_sends_exact_expansion_once() {
        let mut tui = headless_tui();
        let session = tui
            .session_manager
            .create(SessionCreateOptions {
                title: None,
                parent_session_id: None,
                cwd: None,
            })
            .unwrap();

        let directory = std::env::temp_dir().join(format!(
            "hallucinate-picker-{}-{:?}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&directory).unwrap();

        tui.skills = vec![
            skill("alpha", "First", directory.clone()),
            skill("beta", "Second", directory.clone()),
        ];
        tui.pending_skill_names = vec!["beta".into(), "alpha".into()];
        tui.prompt_templates = vec![PromptTemplate {
            name: "draft".into(),
            description: "Test template".into(),
            argument_hint: None,
            content: "  Ask $1 \n".into(),
            file_path: directory.join("draft.md"),
        }];

        let storage = tui.session_manager.current_storage().unwrap();
        let original_transcript_len = tui.transcript.messages().len();
        tui.editor.set_content(" \n ");

        press(&mut tui, KeyCode::Enter);
        assert_eq!(tui.editor.content(), " \n ");

        tui.editor.set_content("/help");
        press(&mut tui, KeyCode::Enter);
        assert_eq!(tui.pending_skill_names, ["beta", "alpha"]);
        assert!(tui.transcript.messages().len() > original_transcript_len);

        let transcript_len = tui.transcript.messages().len();

        let raw = "/draft politely";
        tui.editor.set_content(raw);

        let agent = tui.agent.take();
        press(&mut tui, KeyCode::Enter);
        assert!(
            tui.notice
                .as_ref()
                .unwrap()
                .message
                .contains("still running")
        );
        assert_eq!(tui.editor.content(), raw);

        tui.agent = agent;
        fs::write(&tui.skills[0].file_path, "First body").unwrap();

        press(&mut tui, KeyCode::Enter);
        assert!(tui.notice.as_ref().unwrap().message.contains("beta"));
        assert_eq!(tui.editor.content(), raw);
        assert!(storage.load_messages().unwrap().is_empty());

        fs::write(&tui.skills[1].file_path, "Second body").unwrap();

        let backup = directory.join("session-backup");
        fs::rename(storage.path(), &backup).unwrap();
        fs::create_dir(storage.path()).unwrap();

        press(&mut tui, KeyCode::Enter);
        assert!(
            tui.notice
                .as_ref()
                .unwrap()
                .message
                .contains("Could not save message")
        );
        assert_eq!(tui.editor.content(), raw);
        assert_eq!(tui.pending_skill_names, ["beta", "alpha"]);
        assert!(tui.agent.as_ref().unwrap().messages().is_empty());
        assert!(tui.message_history.is_empty());
        assert_eq!(tui.transcript.messages().len(), transcript_len);

        fs::remove_dir(storage.path()).unwrap();
        fs::rename(backup, storage.path()).unwrap();

        press(&mut tui, KeyCode::Enter);
        let expected = append_skill_blocks("  Ask politely \n", &tui.skills).unwrap();
        assert_eq!(tui.editor.content(), "");
        assert!(tui.pending_skill_names.is_empty());
        assert_eq!(tui.message_history, [raw]);
        assert_eq!(tui.transcript.messages().last().unwrap().content, expected);
        assert!(
            matches!(&storage.load_messages().unwrap()[..], [Message::User(user)] if user.content == expected)
        );
        let completed = tui.agent_completion_rx.recv().await.unwrap();
        assert!(completed.result.is_err());
        assert!(
            matches!(&completed.agent.messages()[0], Message::User(user) if user.content == expected)
        );

        tui.agent = Some(completed.agent);
        assert!(tui.pending_skill_names.is_empty());

        tui.editor.set_content("/skill:alpha old syntax");
        press(&mut tui, KeyCode::Enter);
        assert!(
            matches!(&storage.load_messages().unwrap()[1], Message::User(user) if user.content == "/skill:alpha old syntax")
        );

        let completed = tui.agent_completion_rx.recv().await.unwrap();
        tui.agent = Some(completed.agent);

        tui.pending_skill_names = vec!["alpha".into()];
        assert!(tui.handle_command("/prompts").unwrap());

        press(&mut tui, KeyCode::Enter);
        assert_eq!(tui.editor.content(), "/draft ");
        assert_eq!(tui.pending_skill_names, ["alpha"]);

        let backup = directory.join("session-backup");
        fs::rename(storage.path(), &backup).unwrap();
        fs::create_dir(storage.path()).unwrap();
        assert!(tui.handle_command("/fork").is_err());
        assert_eq!(tui.pending_skill_names, ["alpha"]);

        fs::remove_dir(storage.path()).unwrap();
        fs::rename(backup, storage.path()).unwrap();

        assert_eq!(
            tui.send_message("/resume nonexistent-picker-test", ""),
            Submission::HandledCommand
        );
        assert_eq!(tui.pending_skill_names, ["alpha"]);

        tui.create_empty_session(Some("New session".into()), false)
            .unwrap();
        assert!(tui.pending_skill_names.is_empty());

        tui.pending_skill_names = vec!["alpha".into()];
        assert!(
            tui.handle_command(&format!("/resume {}", session.id))
                .unwrap()
        );
        assert!(tui.pending_skill_names.is_empty());
        assert_eq!(tui.message_history[0], expected);

        tui.pending_skill_names = vec!["beta".into()];
        assert!(tui.handle_command("/fork").unwrap());
        assert!(tui.pending_skill_names.is_empty());
        assert_eq!(tui.message_history[0], expected);

        SessionManager::delete_session(tui.session_manager.current_id().unwrap()).unwrap();
        SessionManager::delete_session(&session.id).unwrap();
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pointer_shape_uses_osc_22_and_restores_default_pointer() {
        let mut output = Vec::new();
        set_link_pointer(&mut output, true).unwrap();
        set_link_pointer(&mut output, false).unwrap();

        assert_eq!(output, b"\x1b]22;pointer\x1b\\\x1b]22;default\x1b\\");
    }

    #[test]
    fn chat_selection_orders_points_for_forward_and_reverse_drags() {
        let forward = ChatSelection {
            anchor: (4, 2),
            focus: (8, 5),
        };
        assert_eq!(forward.bounds(), ((4, 2), (8, 5)));
        assert!(forward.has_range());

        let reverse = ChatSelection {
            anchor: (8, 5),
            focus: (4, 2),
        };
        assert_eq!(reverse.bounds(), ((4, 2), (8, 5)));
    }

    #[test]
    fn a_click_without_drag_is_not_a_text_selection() {
        let selection = ChatSelection {
            anchor: (4, 2),
            focus: (4, 2),
        };
        assert!(!selection.has_range());
    }
}
