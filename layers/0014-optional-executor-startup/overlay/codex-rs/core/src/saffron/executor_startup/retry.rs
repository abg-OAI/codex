//! Re-admit an optional secondary before dispatching a command to it.

use super::STARTUP_BUDGET;
use crate::agents_md::discover_project_instructions;
use crate::environment_selection::TurnEnvironmentState;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::context::ToolInvocation;
use codex_protocol::protocol::TurnEnvironmentSelection;
use std::sync::Arc;

/// A timeout never retries the command. Its handler has not started at this point.
pub(crate) async fn readmit_for_command(
    invocation: &mut ToolInvocation,
    selection: &TurnEnvironmentSelection,
) -> anyhow::Result<TurnEnvironment> {
    let id = &selection.environment_id;
    tokio::time::timeout(STARTUP_BUDGET, prepare_command(invocation, selection))
        .await
        .map_err(|_| {
            anyhow::anyhow!("executor `{id}` did not finish admission within ten seconds")
        })?
        .map_err(|error| anyhow::anyhow!("executor `{id}` admission: {error:#}"))
}

async fn prepare_command(
    invocation: &mut ToolInvocation,
    selection: &TurnEnvironmentSelection,
) -> anyhow::Result<TurnEnvironment> {
    let id = selection.environment_id.as_str();
    let session = &invocation.session;
    let step = &invocation.step_context;
    let bindings = &session.services.turn_environments;
    let (prepared, ready) = bindings.prepare_readmission(selection.clone()).await?;
    discover_project_instructions(&step.turn.config, &ready).await?;
    let admitted = session
        .install_executor_readmission(step, selection, prepared)
        .await?;

    // Resolve instructions and plugin hooks under the same policy as normal model steps.
    // Keep the original call's settings, tool plan and all other executor bindings.
    let refreshed = session
        .capture_speculative_step_context(Arc::clone(&step.turn), &invocation.cancellation_token)
        .await?;
    let current = refreshed.environments.resolve_env(Some(id))?;
    anyhow::ensure!(
        current.selection == admitted.selection
            && Arc::ptr_eq(&current.attachment, &admitted.attachment),
        "executor workspace or permissions changed during admission; reissue the command"
    );
    if refreshed.loaded_agents_md != step.loaded_agents_md {
        anyhow::bail!("Updated project instructions will be available in the next model step. Review them before reissuing this command. The command has not run.");
    }

    let step = Arc::make_mut(&mut invocation.step_context);
    let state = step
        .environments
        .environments
        .iter_mut()
        .find(|state| state.selection() == selection)
        .ok_or_else(|| anyhow::anyhow!("executor is no longer selected"))?;
    *state = TurnEnvironmentState::Ready(current.clone());
    step.executor_hook_sources.extend(
        refreshed
            .executor_hook_sources
            .iter()
            .filter(|source| source.environment_id == id)
            .cloned(),
    );
    Ok(current.clone())
}
