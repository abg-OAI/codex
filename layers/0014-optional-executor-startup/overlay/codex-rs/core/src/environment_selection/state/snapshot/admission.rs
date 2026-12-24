//! Update captured bindings without consulting the live executor registry.

use super::Lifecycle;
use super::TurnEnvironment;
use super::TurnEnvironmentSelection;
use super::TurnEnvironmentSnapshot;
use super::TurnEnvironmentState;

impl TurnEnvironmentSnapshot {
    /// Restore excluded selections at their positions among the active bindings.
    pub(in crate::environment_selection) fn with_unavailable(
        mut self,
        unavailable: &[(usize, TurnEnvironmentSelection)],
    ) -> Self {
        for (index, selection) in unavailable {
            self.environments.insert(
                (*index).min(self.environments.len()),
                unavailable_state(selection),
            );
        }
        self
    }

    /// Wait only for the requested binding. Each remote shares the caller's startup deadline.
    pub(crate) async fn resolve_for_startup(&self, id: &str) -> anyhow::Result<TurnEnvironment> {
        let state = self
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("executor is not registered"))?;
        let Lifecycle::Starting(starting) = &state.lifecycle else {
            return Ok(state.for_execution(self.status_mode)?.clone());
        };
        let resolved = starting.resolution.clone().await?;
        let ready = TurnEnvironmentState::from_resolution(starting.clone(), Some(Ok(resolved)));
        Ok(ready.for_execution(self.status_mode)?.clone())
    }

    /// Preserve selection order even when remote startup finishes out of order.
    /// An exclusion reserves its ID even if the executor has disappeared.
    pub(crate) fn apply_admission(
        &mut self,
        selections: &[TurnEnvironmentSelection],
        admitted: Vec<TurnEnvironment>,
    ) {
        let previous = std::mem::take(self);
        self.status_mode = previous.status_mode;
        let mut captured = previous.into_states_by_id();
        for environment in admitted {
            captured.insert(
                environment.selection.environment_id.clone(),
                TurnEnvironmentState::ready(environment),
            );
        }
        for selection in selections {
            if selection.config.is_unavailable() {
                self.environments.push(unavailable_state(selection));
            } else if let Some(state) = captured.remove(&selection.environment_id) {
                self.environments.push(state);
            }
        }
    }

    /// Update only the selection that authorized the command.
    pub(crate) fn replace_selection(
        &mut self,
        selection: &TurnEnvironmentSelection,
        environment: TurnEnvironment,
    ) -> bool {
        let Some(state) = self
            .environments
            .iter_mut()
            .find(|state| state.selection() == selection)
        else {
            return false;
        };
        *state = TurnEnvironmentState::ready(environment);
        true
    }
}

fn unavailable_state(selection: &TurnEnvironmentSelection) -> TurnEnvironmentState {
    TurnEnvironmentState {
        lifecycle: Lifecycle::Failed {
            selection: selection.clone(),
            required_skills: Vec::new(),
            error: selection
                .config
                .failure_reason()
                .unwrap_or("executor is unavailable for this thread")
                .to_string(),
        },
    }
}
