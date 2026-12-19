//! Prepare one binding without publishing it, then install it in both selection sets.

use super::*;

pub(crate) struct PreparedExecutor(SelectedTurnEnvironment);

impl ThreadEnvironments {
    /// Uses the active turn defaults and the current transport, leaving snapshots
    /// and inherited children untouched until the owner publishes the admitted binding.
    pub(crate) async fn prepare_readmission(
        &self,
        mut selection: TurnEnvironmentSelection,
    ) -> anyhow::Result<(PreparedExecutor, TurnEnvironment)> {
        let environment = self
            .environment_manager
            .get_environment(&selection.environment_id)
            .filter(|env| env.is_remote())
            .ok_or_else(|| anyhow::anyhow!("executor is no longer registered as a remote"))?;
        let (selection, origin) = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            anyhow::ensure!(
                state
                    .unavailable
                    .iter()
                    .any(|(_, current)| current == &selection),
                "executor selection or workspace changed before admission"
            );
            let configured = self
                .configured
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            anyhow::ensure!(
                selection.config == EnvironmentConfigState::RetryableUnavailable
                    && configured.unavailable.iter().any(|(_, granted)| {
                        granted.environment_id == selection.environment_id
                            && granted.config == EnvironmentConfigState::RetryableUnavailable
                    }),
                "executor is not eligible for readmission in this thread"
            );
            selection.config = EnvironmentConfigState::FromThread;
            resolve_selection_config(selection, &state.thread_defaults)
        };
        environment.readmit_for_command().await?;
        let (attachment, guard, _) =
            EnvironmentAttachment::new(&selection.environment_id, environment);
        let binding = Self::start_environment(
            selection.clone(),
            origin,
            Arc::clone(&attachment),
            Arc::new(guard),
            /*owner_config_result*/ None,
            /*binding_id*/ None,
            /*pending_completion*/ None,
            &self.local_shell,
            &self.shell_snapshot,
            None,
        );
        let resolved = binding
            .resolution
            .clone()
            .await
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        let ready = resolved
            .into_turn_environment(selection, origin, attachment)
            .map_err(anyhow::Error::msg)?;
        Ok((PreparedExecutor(binding), ready))
    }

    /// Replace just the selected placeholder in each workspace that was admitted.
    /// Other bindings retain their connection state and position.
    pub(crate) fn install_readmission(
        &self,
        prepared: PreparedExecutor,
        selection: &TurnEnvironmentSelection,
        same_thread_workspace: bool,
    ) -> anyhow::Result<bool> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut configured = self
            .configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let binding = prepared.0;
        let id = &selection.environment_id;
        anyhow::ensure!(
            self.environment_manager
                .get_environment(id)
                .is_some_and(|env| Arc::ptr_eq(&env, &binding.attachment.environment)),
            "executor registration changed during admission"
        );
        let active_config =
            EnvironmentConfigState::Ready(state.thread_defaults.for_selection(selection));
        anyhow::ensure!(
            binding.selection.config == active_config,
            "executor permissions changed during admission"
        );
        let active_slot = state
            .unavailable
            .iter()
            .position(|(_, s)| s == selection)
            .ok_or_else(|| anyhow::anyhow!("executor selection changed during admission"))?;
        let thread_slot = if same_thread_workspace
            && active_config
                == EnvironmentConfigState::Ready(
                    configured.thread_defaults.for_selection(selection),
                ) {
            configured
                .unavailable
                .iter()
                .position(|(_, s)| s == selection)
        } else {
            None
        };

        let (attachment, guard, events) =
            EnvironmentAttachment::new(id, Arc::clone(&binding.attachment.environment));
        if let Some(streams) = &state.connection_events {
            streams.add(events, &attachment.detached);
        }
        let active_binding = binding.for_turn(
            attachment,
            Arc::new(guard),
            &self.local_shell,
            &self.shell_snapshot,
            None,
        );
        state.replace_unavailable(active_slot, active_binding);
        if let Some(slot) = thread_slot {
            configured.replace_unavailable(slot, binding);
        }
        Ok(thread_slot.is_some())
    }
}

impl ThreadEnvironmentsState {
    fn replace_unavailable(&mut self, slot: usize, binding: SelectedTurnEnvironment) {
        // The stored position counts all selections, including earlier unavailable ones.
        let (position, _) = self.unavailable.remove(slot);
        let index = position.saturating_sub(slot).min(self.environments.len());
        self.environments.insert(index, binding);
    }
}
