//! Bounded admission of remote executors before a thread exposes their capabilities.

mod retry;
pub(crate) use retry::readmit_for_command;

use crate::agents_md::DiscoveredProjectInstructions;
use crate::agents_md::discover_project_instructions;
use crate::config::Config;
use crate::environment_selection::ThreadEnvironments;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::environment_selection::retain_unavailable_selections;
use crate::session::ExecutorDiscovery;
use crate::session::ThreadEnvironmentDefaults;
use crate::session::turn_context::TurnEnvironment;
use crate::shell::Shell;
use crate::shell_snapshot::ShellSnapshot;
use codex_exec_server::EnvironmentManager;
use codex_extension_api::ExtensionDataInit;
use codex_features::Feature;
use codex_protocol::error::CodexErr;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::TurnEnvironmentSelection;
use futures::StreamExt;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

const STARTUP_BUDGET: Duration = Duration::from_secs(10);

/// Records caller intent before native defaults turn an omitted selection into a list.
#[derive(Clone, Copy)]
struct ImplicitSelection(bool);

/// Marks automatically chosen executors without adding a user configuration option.
pub fn record_selection_intent(init: &mut ExtensionDataInit, implicit: bool) {
    if init.get::<ImplicitSelection>().is_none() {
        init.insert(ImplicitSelection(implicit));
    }
}

/// Inputs needed to admit executor bindings without starting their shell snapshots.
pub(crate) struct StartupEnvironments {
    pub(crate) manager: Arc<EnvironmentManager>,
    pub(crate) shell: Shell,
    pub(crate) defaults: ThreadEnvironmentDefaults,
    pub(crate) selections: Vec<TurnEnvironmentSelection>,
    pub(crate) inherited: TurnEnvironmentSnapshot,
    pub(crate) project_instructions_pinned: bool,
    pub(crate) executor_discovery: Option<Arc<ExecutorDiscovery>>,
}

/// Admitted selections, reusable bindings and completed instruction discovery.
pub(crate) struct AdmittedEnvironments {
    pub(crate) selections: Vec<TurnEnvironmentSelection>,
    pub(crate) inherited: TurnEnvironmentSnapshot,
    pub(crate) instructions: Vec<DiscoveredProjectInstructions>,
    pub(crate) warnings: Vec<String>,
}

/// Admits remote executors before exposing their capabilities.
/// An implicit local primary may omit failed secondaries; explicit selections must succeed.
/// Explicit pending owners stay deferred when DeferredExecutor is enabled.
/// Pinned review snapshots already carry ready inherited bindings and their instructions.
pub(crate) async fn prepare(
    config: &Config,
    init: &ExtensionDataInit,
    mut startup: StartupEnvironments,
) -> anyhow::Result<AdmittedEnvironments> {
    let implicit = init
        .get::<ImplicitSelection>()
        .is_some_and(|intent| intent.0);
    // A child can inherit its parent's restriction, but never the right to lift it.
    let mut inherited = startup.inherited.all_selections();
    for selected in startup.selections.iter_mut().chain(&mut inherited) {
        if selected.config == EnvironmentConfigState::RetryableUnavailable {
            selected.config = EnvironmentConfigState::Unavailable;
        }
    }
    retain_unavailable_selections(&inherited, &mut startup.selections);
    let optional_secondaries = implicit
        && startup
            .manager
            .default_environment()
            .is_some_and(|environment| !environment.is_remote());
    let mut result = AdmittedEnvironments {
        selections: startup.selections,
        inherited: startup.inherited,
        instructions: Vec::new(),
        warnings: Vec::new(),
    };
    let admitted = if startup.project_instructions_pinned {
        Vec::new()
    } else {
        admit(
            config,
            startup.manager,
            startup.shell,
            startup.defaults,
            startup.executor_discovery.as_deref(),
            optional_secondaries,
            &mut result,
        )
        .await?
    };
    result
        .inherited
        .apply_admission(&result.selections, admitted);
    Ok(result)
}

async fn admit(
    config: &Config,
    manager: Arc<EnvironmentManager>,
    shell: Shell,
    defaults: ThreadEnvironmentDefaults,
    executor_discovery: Option<&ExecutorDiscovery>,
    optional_secondaries: bool,
    result: &mut AdmittedEnvironments,
) -> anyhow::Result<Vec<TurnEnvironment>> {
    let remote: Vec<_> = result
        .selections
        .iter()
        .filter(|selection| {
            // Native workers keep offline bindings on their original handles.
            // Codex checks the parent's grant on resume and owns reconnection.
            if result
                .inherited
                .get(&selection.environment_id)
                .is_some_and(|binding| binding.inherited_offline())
            {
                return false;
            }
            !selection.config.is_unavailable()
                && !(config.features.enabled(Feature::DeferredExecutor)
                    && !optional_secondaries
                    && matches!(selection.config, EnvironmentConfigState::Pending))
                && manager
                    .get_environment(&selection.environment_id)
                    .is_none_or(|environment| environment.is_remote())
        })
        .cloned()
        .collect();
    if remote.is_empty() {
        return Ok(Vec::new());
    }
    let deadline = Instant::now() + STARTUP_BUDGET;
    let discovery = ThreadEnvironments::new(
        manager,
        shell,
        defaults,
        ShellSnapshot::disabled(),
        result.inherited.clone(),
        true,
        /*executor_discovery*/ None,
    )
    .with_unavailable_selections(&result.selections);
    discovery.update_configured_selections(&remote);
    let snapshot = discovery.configured_snapshot_now();
    let mut pending = futures::stream::iter(remote)
        .map(|selection| {
            let snapshot = &snapshot;
            async move {
                let admitted = tokio::time::timeout_at(deadline, async {
                    let environment = snapshot
                        .resolve_for_startup(&selection.environment_id)
                        .await?;
                    let instructions = discover_project_instructions(config, &environment).await?;
                    Ok::<_, anyhow::Error>((environment, instructions))
                })
                .await
                .map_err(|_| anyhow::anyhow!("shared 10-second startup deadline elapsed"))
                .and_then(|result| result);
                (selection, admitted)
            }
        })
        .buffer_unordered(16);
    let mut admitted_remotes = Vec::new();
    while let Some((selection, admitted)) = pending.next().await {
        match admitted {
            Ok((environment, instructions)) => {
                admitted_remotes.push(environment);
                result.instructions.push(instructions);
            }
            Err(error) if optional_secondaries => {
                if let Some(selected) = result
                    .selections
                    .iter_mut()
                    .find(|selected| selected.environment_id == selection.environment_id)
                {
                    selected.config = if selected.config == EnvironmentConfigState::FromThread {
                        EnvironmentConfigState::RetryableUnavailable
                    } else {
                        EnvironmentConfigState::Unavailable
                    };
                }
                result.warnings.push(format!(
                    "Executor `{}` is unavailable for this thread: {error}",
                    selection.environment_id
                ));
            }
            Err(error) => {
                return Err(CodexErr::InvalidRequest(format!(
                    "Required executor `{}` could not complete startup: {error}",
                    selection.environment_id
                ))
                .into());
            }
        }
    }
    // Inventory prewarming has its own timeout. A slow inventory must not exclude
    // a remote that met the deadline for readiness and project instructions.
    if let Some(discovery) = executor_discovery {
        discovery.ensure_capacity(admitted_remotes.len());
        futures::future::join_all(
            admitted_remotes
                .iter()
                .map(|remote| discovery.prewarm(remote)),
        )
        .await;
    }
    Ok(admitted_remotes)
}

#[cfg(test)]
#[path = "executor_startup_tests.rs"]
mod tests;
