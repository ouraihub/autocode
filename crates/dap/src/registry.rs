use anyhow::Result;
use async_trait::async_trait;
use collections::FxHashMap;
use fs::Fs;
use gpui::{App, BackgroundExecutor, Global, SharedString};
use language::LanguageName;
use parking_lot::RwLock;
use task::{
    AdapterSchema, AdapterSchemas, DebugRequest, DebugScenario, SpawnInTerminal, TaskTemplate,
};

use crate::adapters::{DebugAdapter, DebugAdapterName};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Inputs a [DapScaffolder] may inspect while probing a worktree.
///
/// File access goes through [Fs] so that probing also works for remote worktrees.
pub struct ScaffoldContext {
    pub fs: Arc<dyn Fs>,
    /// Absolute path of the worktree root being probed.
    pub worktree_root: PathBuf,
    /// Absolute path of the buffer the user is currently looking at, when any.
    /// Scaffolders use it to rank candidates belonging to the same package first.
    pub active_file: Option<PathBuf>,
    /// Adapters that are actually available; a scaffolder must not propose others.
    pub available_adapters: Vec<DebugAdapterName>,
}

impl ScaffoldContext {
    /// Directory of [Self::active_file], relative to nothing in particular.
    pub fn active_dir(&self) -> Option<&Path> {
        self.active_file.as_deref().and_then(Path::parent)
    }
}

/// A debug scenario a [DapScaffolder] proposes for a detected project.
///
/// A candidate deliberately stops at the build task: turning a [TaskTemplate] into a
/// [DebugScenario] stays the job of [DapLocator], so there is a single authority for it.
pub struct ScenarioCandidate {
    /// Label shown to the user, also used as the scenario label.
    pub label: String,
    /// Build task that produces the debuggee.
    pub build: TaskTemplate,
    pub adapter: DebugAdapterName,
    /// Locator that converts [Self::build] into a scenario. Named explicitly so that
    /// scenario construction does not depend on locator map iteration order.
    pub locator: SharedString,
}

/// Given a user build configuration, locator creates a fill-in debug target ([DebugScenario]) on behalf of the user.
#[async_trait]
pub trait DapLocator: Send + Sync {
    fn name(&self) -> SharedString;
    /// Determines whether this locator can generate debug target for given task.
    async fn create_scenario(
        &self,
        build_config: &TaskTemplate,
        resolved_label: &str,
        adapter: &DebugAdapterName,
    ) -> Option<DebugScenario>;

    async fn run(
        &self,
        build_config: SpawnInTerminal,
        executor: BackgroundExecutor,
    ) -> Result<DebugRequest>;
}

/// Probes a worktree for debuggable projects and proposes ready-to-run scenarios,
/// so that users do not have to author `debug.json` by hand.
///
/// Implementations must be cheap and side-effect free: inspect manifests through
/// [ScaffoldContext::fs] and return at most a handful of candidates. Spawning build
/// tools is not allowed here, because scaffolding runs while the user opens the UI.
#[async_trait]
pub trait DapScaffolder: Send + Sync {
    fn name(&self) -> SharedString;
    /// Returns candidates for the probed worktree, or an empty vector when the
    /// scaffolder does not recognize the project.
    async fn scaffold(&self, context: &ScaffoldContext) -> Vec<ScenarioCandidate>;
}

#[derive(Default)]
struct DapRegistryState {
    adapters: BTreeMap<DebugAdapterName, Arc<dyn DebugAdapter>>,
    locators: FxHashMap<SharedString, Arc<dyn DapLocator>>,
    scaffolders: FxHashMap<SharedString, Arc<dyn DapScaffolder>>,
}

#[derive(Clone, Default)]
/// Stores available debug adapters.
pub struct DapRegistry(Arc<RwLock<DapRegistryState>>);
impl Global for DapRegistry {}

impl DapRegistry {
    pub fn global(cx: &mut App) -> &mut Self {
        cx.default_global::<Self>()
    }

    pub fn add_adapter(&self, adapter: Arc<dyn DebugAdapter>) {
        let name = adapter.name();
        let _previous_value = self.0.write().adapters.insert(name, adapter);
    }

    pub fn add_locator(&self, locator: Arc<dyn DapLocator>) {
        self.0.write().locators.insert(locator.name(), locator);
    }

    pub fn add_scaffolder(&self, scaffolder: Arc<dyn DapScaffolder>) {
        self.0
            .write()
            .scaffolders
            .insert(scaffolder.name(), scaffolder);
    }

    pub fn remove_adapter(&self, name: &str) {
        self.0.write().adapters.remove(name);
    }

    pub fn remove_locator(&self, locator: &str) {
        self.0.write().locators.remove(locator);
    }

    pub fn remove_scaffolder(&self, scaffolder: &str) {
        self.0.write().scaffolders.remove(scaffolder);
    }

    pub fn adapter_language(&self, adapter_name: &str) -> Option<LanguageName> {
        self.adapter(adapter_name)
            .and_then(|adapter| adapter.adapter_language_name())
    }

    pub fn adapters_schema(&self) -> task::AdapterSchemas {
        let mut schemas = vec![];

        let adapters = &self.0.read().adapters;

        for (name, adapter) in adapters.into_iter() {
            schemas.push(AdapterSchema {
                adapter: name.clone().into(),
                schema: adapter.dap_schema(),
            });
        }

        AdapterSchemas(schemas)
    }

    pub fn locators(&self) -> FxHashMap<SharedString, Arc<dyn DapLocator>> {
        self.0.read().locators.clone()
    }

    /// Registered scaffolders, ordered by name so that generated candidates keep a
    /// stable order across invocations.
    pub fn scaffolders(&self) -> Vec<Arc<dyn DapScaffolder>> {
        let mut scaffolders: Vec<_> = self.0.read().scaffolders.values().cloned().collect();
        scaffolders.sort_by_key(|scaffolder| scaffolder.name());
        scaffolders
    }

    pub fn adapter(&self, name: &str) -> Option<Arc<dyn DebugAdapter>> {
        self.0.read().adapters.get(name).cloned()
    }

    pub fn enumerate_adapters<B: FromIterator<DebugAdapterName>>(&self) -> B {
        self.0.read().adapters.keys().cloned().collect()
    }
}

/// Upper bound on generated scenarios, so that a large monorepo cannot flood the UI.
pub const MAX_SCAFFOLDED_SCENARIOS: usize = 20;

/// Probes `context` with every scaffolder and converts the proposed candidates into
/// scenarios through their locators.
///
/// Both maps are passed by value because the caller must clone them out of the registry
/// lock before awaiting.
pub async fn scaffold_scenarios(
    scaffolders: Vec<Arc<dyn DapScaffolder>>,
    locators: FxHashMap<SharedString, Arc<dyn DapLocator>>,
    context: ScaffoldContext,
) -> Vec<DebugScenario> {
    let mut scenarios = Vec::new();
    let mut seen_labels = Vec::new();

    for scaffolder in scaffolders {
        for candidate in scaffolder.scaffold(&context).await {
            if scenarios.len() >= MAX_SCAFFOLDED_SCENARIOS {
                return scenarios;
            }
            if seen_labels.contains(&candidate.label) {
                continue;
            }
            let Some(locator) = locators.get(&candidate.locator) else {
                log::warn!(
                    "dap.scaffolder.locator_missing scaffolder={} locator={}",
                    scaffolder.name(),
                    candidate.locator
                );
                continue;
            };
            let Some(scenario) = locator
                .create_scenario(&candidate.build, &candidate.label, &candidate.adapter)
                .await
            else {
                log::warn!(
                    "dap.scaffolder.scenario_rejected scaffolder={} locator={}",
                    scaffolder.name(),
                    candidate.locator
                );
                continue;
            };
            seen_labels.push(candidate.label);
            scenarios.push(scenario);
        }
    }

    scenarios
}
