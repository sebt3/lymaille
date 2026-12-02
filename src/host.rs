//! Session mounting facade: the complete session from the pieces only the host owns.
//!
//! The host gives the façade what it owns alone — the agent definition, the toolset context, the resolved toolsets,
//! the capabilities, the store, the provider, the profile, the clock, the sink and the redactor — and the equipment of
//! the native modules of the session nature through the chained setters. [`SessionHost::runner`] then mounts the whole
//! session at once: the native modules of the table beside the presented toolsets, `session_context()`, the rendered
//! system prompt, the segment tool definitions, the `skill` tool and the compaction strategy, so that forgetting one
//! brick is a visible mount failure and never a silent degradation (`agent-sessions/session#FR-20`,
//! `sebt3/lymaille#28`). The bricks stay public for a host that composes by hand (`./toolsets/toolsets.sdd`,
//! `./runtime/runtime.sdd`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use rhai::{Engine as RhaiEngine, Module, Shared};
use serde_json::Value;

use crate::agents::{AgentDefinition, AgentStore, InferenceProvider, ProviderSummarizer, ResolvedProfile};
use crate::clock::Clock;
use crate::context::{Budget, CompactionStrategy, DefaultStrategy};
use crate::delegation::{
    InferenceLimiter, LocalCounter, MainAgent, ResultCollector, RunRegistry, SubagentLauncher,
    delegate_module, result_module,
};
#[cfg(feature = "embedder")]
use crate::modules::SemanticIndex;
use crate::modules::{
    MemoryAccess, MemoryLevel, MemoryScopes, MemoryStore, NativeModule, TodoList, memory_module,
    memory_module_name, memory_module_read_only, native_modules, session_module, todo_module,
};
use crate::runtime::{RestoredSession, TurnConfig, TurnRunner, rhai_pad_definition};
use crate::scratchpad::{
    Capabilities, EngineBuilder, Presentation, Scratchpad, ScratchpadEngine, ScratchpadLimits,
    ScratchpadResult,
};
use crate::secret::DefaultSecretDetector;
use crate::session::{
    CancelHandle, EventSink, ModelSnapshot, Redactor, SegmentContext, SessionEdits, SessionId, SessionState,
    SessionStore, TurnLock,
};
use crate::toolsets::ResolvedContext;
use crate::toolsets::{
    ConfigStores, ContextStore, ContextType, ContextTypeStore, DraftStore, InspectionSlot, SessionIndex,
    SessionMeta, Skill, SkillTool, Toolset, ToolsetContext, ToolsetsError, assemble, builder_registration,
    builtin_rhai_pad_skill, check_context, config_registration, render_prompt, select_toolsets,
    session_context_registration, skill_definition,
};

/// The registration of one equipment of the host: it runs at mount time, knowing the session identifier.
type Registration = Box<dyn FnOnce(SessionId, &mut RhaiEngine) -> ScratchpadResult<()>>;

/// The Rhai module of one Memory level, built at mount time from the scopes of the session and the access of its nature.
type MemoryMount = Box<dyn FnOnce(MemoryScopes, MemoryAccess) -> Module>;

/// The Rhai module of `delegate`, built at mount time over the registry and the limiter of the session.
type DelegateMount = Box<dyn FnOnce(CancelHandle) -> Module>;

/// The gate searching the context types of `check_context`: `None` keeps the incompatibility to the role gaps.
type ContextGate = Box<dyn Fn(&str) -> Option<ContextType> + Send + Sync>;

/// What the turn reserves for the rendered prompt when the host gives no budget.
const DEFAULT_PROMPT_TOKENS: u64 = 1_000;

/// The session mounting facade.
///
/// `P` is the inference provider, `C` the compaction strategy, given to [`SessionHost::with_compaction`] and
/// defaulting at construction to [`DefaultStrategy`] over [`ProviderSummarizer`] of the same provider, and `S` the
/// session store.
pub struct SessionHost<P, C, S> {
    parts: Parts<P, S>,
    strategy: C,
}

/// Everything the façade holds before mounting, but the compaction strategy.
struct Parts<P, S> {
    definition: AgentDefinition,
    context: ToolsetContext,
    meta: SessionMeta,
    toolsets: Vec<Toolset>,
    capabilities: Capabilities,
    store: S,
    provider: P,
    profile: ResolvedProfile,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn EventSink>,
    redactor: Arc<Redactor>,
    cancel: CancelHandle,
    budget: Option<Budget>,
    max_steps: Option<u32>,
    overrun: Option<Duration>,
    turn_lock: Option<Arc<dyn TurnLock>>,
    gate: Option<ContextGate>,
    memory: BTreeMap<MemoryLevel, MemoryMount>,
    delegate: Option<DelegateMount>,
    collector: Option<Arc<ResultCollector>>,
    builder: Option<Registration>,
    config: Option<Registration>,
    slot: Arc<InspectionSlot>,
    #[cfg(feature = "embedder")]
    skill_index: Option<SemanticIndex>,
}

impl<P, C, S> std::fmt::Debug for SessionHost<P, C, S> {
    /// Opaque: the mounted collaborators hold host data.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHost").finish_non_exhaustive()
    }
}

impl<P: InferenceProvider + Clone, S: SessionStore>
    SessionHost<P, DefaultStrategy<ProviderSummarizer<P>>, S>
{
    /// Builds the façade of one session from its mandatory parts: the agent definition, the toolset context and the
    /// session metadata, the resolved toolsets the session runs (`assemble` mounts the ones the selection keeps), the
    /// capabilities, the session store, the inference provider, the resolved model profile, the shared clock, the
    /// event sink and the session redactor. The rendered context given to the modules derives from the toolset
    /// context by resolution at mount time: the host does not give it twice. The compaction strategy is the default
    /// one over a [`ProviderSummarizer`] of the same provider and profile, until
    /// [`SessionHost::with_compaction`] replaces it.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "the signature is the contract of src/host.sdd: eleven distinct collaborators of one session"
    )]
    pub fn new(
        definition: AgentDefinition,
        context: ToolsetContext,
        meta: SessionMeta,
        toolsets: Vec<Toolset>,
        capabilities: Capabilities,
        store: S,
        provider: P,
        profile: ResolvedProfile,
        clock: Arc<dyn Clock>,
        sink: Arc<dyn EventSink>,
        redactor: Arc<Redactor>,
    ) -> Self {
        let strategy = DefaultStrategy::new(
            ProviderSummarizer::new(provider.clone(), profile.clone()),
            profile.replay(),
        );
        Self {
            parts: Parts {
                definition,
                context,
                meta,
                toolsets,
                capabilities,
                store,
                provider,
                profile,
                clock,
                sink,
                redactor,
                cancel: CancelHandle::new(),
                budget: None,
                max_steps: None,
                overrun: None,
                turn_lock: None,
                gate: None,
                memory: BTreeMap::new(),
                delegate: None,
                collector: None,
                builder: None,
                config: None,
                slot: Arc::new(InspectionSlot::new()),
                #[cfg(feature = "embedder")]
                skill_index: None,
            },
            strategy,
        }
    }
}

impl<P: InferenceProvider, C: CompactionStrategy, S: SessionStore> SessionHost<P, C, S> {
    /// Replaces the compaction strategy by the one the host gives, used as such at mount.
    #[must_use]
    pub fn with_compaction<C2: CompactionStrategy>(self, strategy: C2) -> SessionHost<P, C2, S> {
        SessionHost {
            parts: self.parts,
            strategy,
        }
    }

    /// Sets the context budget of the [`crate::TurnConfig`] of the mounted runner.
    #[must_use]
    pub const fn with_budget(mut self, budget: Budget) -> Self {
        self.parts.budget = Some(budget);
        self
    }

    /// Sets the maximum number of model calls per turn (see [`crate::TurnConfig::with_max_steps`]).
    #[must_use]
    pub const fn with_max_steps(mut self, max_steps: u32) -> Self {
        self.parts.max_steps = Some(max_steps);
        self
    }

    /// Sets the delay after which `Overrun` is emitted (see [`crate::TurnConfig::with_overrun`]).
    #[must_use]
    pub const fn with_overrun(mut self, overrun: Duration) -> Self {
        self.parts.overrun = Some(overrun);
        self
    }

    /// Sets the turn gate of the host (see [`crate::TurnConfig::with_turn_lock`]).
    #[must_use]
    pub fn with_turn_lock(mut self, turn_lock: Arc<dyn TurnLock>) -> Self {
        self.parts.turn_lock = Some(turn_lock);
        self
    }

    /// Gives the semantic index of the skills (`agent-sessions/modules#FR-15`): the `skill` tool mounted then accepts
    /// the `query` argument.
    #[cfg(feature = "embedder")]
    #[must_use]
    pub fn with_skill_index(mut self, index: SemanticIndex) -> Self {
        self.parts.skill_index = Some(index);
        self
    }

    /// Gives the gate searching the context types: with it, [`ToolsetsError::Incompatible`] covers the gaps of the
    /// context types beside the role gaps; without it, it covers the role gaps only
    /// (`agent-sessions/toolsets#FR-4`, `../toolsets/compat.sdd`).
    #[must_use]
    pub fn with_context_lookup<F>(mut self, lookup: F) -> Self
    where
        F: Fn(&str) -> Option<ContextType> + Send + Sync + 'static,
    {
        self.parts.gate = Some(Box::new(lookup));
        self
    }

    /// Mounts the `delegate` module over the registry of the host: the launcher lives in the registry
    /// (`./delegation/run.sdd`). Without it, the module of the table is not mounted, and introspection says so.
    #[must_use]
    pub fn with_delegate<L: SubagentLauncher>(mut self, registry: Arc<RunRegistry<L>>) -> Self {
        if let Some(main) = MainAgent::from_definition(&self.parts.definition) {
            let profile = self.parts.profile.clone();
            let redactor = Arc::clone(&self.parts.redactor);
            self.parts.delegate = Some(Box::new(move |cancel| {
                let limiter = Arc::new(InferenceLimiter::new(
                    profile.concurrency(),
                    Arc::new(LocalCounter::new()),
                ));
                delegate_module(main, registry, limiter, cancel, redactor)
            }));
        }
        self
    }

    /// Mounts the `result` module over the collector of the host (`./delegation/result.sdd`). Without it, the module
    /// of the table is not mounted, and introspection says so.
    #[must_use]
    pub fn with_result(mut self, collector: Arc<ResultCollector>) -> Self {
        self.parts.collector = Some(collector);
        self
    }

    /// Mounts the `toolset_builder` module of the configuration agent over the draft stores of the host, with the
    /// library secret detector (the same stores as [`builder_registration`]). Without it, the module of the table is
    /// not mounted, and introspection says so.
    #[must_use]
    pub fn with_toolset_builder<T, D>(mut self, toolsets: T, drafts: D) -> Self
    where
        T: crate::toolsets::ToolsetStore + 'static,
        D: DraftStore + 'static,
    {
        let redactor = Arc::clone(&self.parts.redactor);
        self.parts.builder = Some(Box::new(move |_id, engine| {
            let detector: Arc<dyn crate::SecretDetector> = Arc::new(DefaultSecretDetector);
            let registration = builder_registration(toolsets, drafts, (*redactor).clone(), detector);
            registration(engine)
        }));
        self
    }

    /// Mounts the `contexts`, `sessions` and `inspect` modules of the configuration agent, over the same stores as
    /// [`config_registration`]. Without them, the modules of the table are not mounted, and introspection says so.
    #[must_use]
    pub fn with_config_stores<A, T, Y, K, I, X>(
        mut self,
        stores: ConfigStores<A, T, Y, K>,
        index: I,
        sessions: X,
    ) -> Self
    where
        A: AgentStore + 'static,
        T: crate::toolsets::ToolsetStore + 'static,
        Y: ContextTypeStore + 'static,
        K: ContextStore + 'static,
        I: SessionIndex + 'static,
        X: SessionStore + 'static,
    {
        let redactor = Arc::clone(&self.parts.redactor);
        let sink = Arc::clone(&self.parts.sink);
        let clock = Arc::clone(&self.parts.clock);
        let slot = Arc::clone(&self.parts.slot);
        self.parts.config = Some(Box::new(move |id, engine| {
            let env = crate::toolsets::ConfigEnv::new((*redactor).clone(), sink, clock, id);
            let registration = config_registration(stores, index, sessions, slot, env);
            registration(engine)
        }));
        self
    }

    /// Gives the store of one Memory level: the module of that level of the table is then mounted, its
    /// [`MemoryScopes`] built on the user and shared role references of the context. Without a level's store, the
    /// module is not mounted, and introspection says so.
    #[must_use]
    pub fn with_memory_store<M: MemoryStore + 'static>(mut self, level: MemoryLevel, store: Arc<M>) -> Self {
        let sink = Arc::clone(&self.parts.sink);
        let clock = Arc::clone(&self.parts.clock);
        let mount = move |scopes, access| match access {
            MemoryAccess::Read => memory_module_read_only(level, store, scopes, sink, clock),
            MemoryAccess::ReadWrite => memory_module(level, store, scopes, sink, clock),
        };
        let _previous = self.parts.memory.insert(level, Box::new(mount));
        self
    }

    /// Mounts the session on the state the host built by [`SessionState::new`]: the runner is then ready for
    /// [`TurnRunner::run_turn`].
    ///
    /// # Errors
    ///
    /// Returns [`ToolsetsError::Incompatible`] when the context does not satisfy the requirements of the selected
    /// toolsets — role gaps, and context type gaps when the lookup gate was given — in which case nothing is mounted
    /// nor registered. The other mount failures come back in the [`ToolsetsError`] variant of the failing brick.
    pub fn runner(self, state: SessionState) -> Result<TurnRunner<P, C, S>, ToolsetsError> {
        self.mount(state, Scratchpad::new)
    }

    /// Mounts the session on a state restored by [`crate::restore_session`]: the same runner as [`SessionHost::runner`],
    /// opened on the restored state, and the re-rendered [`SegmentContext`] — the runner opens the `Restore` segment
    /// when that context differs from the last saved one (`agent-sessions/session#FR-11`). The pad of the restored
    /// session is not reusable: its engine lacks the registrations of the façade, so the façade restores the state of
    /// the pad on its own engine.
    ///
    /// # Errors
    ///
    /// Same failures as [`SessionHost::runner`].
    pub fn restore_runner(self, restored: RestoredSession) -> Result<TurnRunner<P, C, S>, ToolsetsError> {
        let (state, _pad, _notices) = restored.into_parts();
        let variables = state.variables().clone();
        let functions = state.functions().clone();
        self.mount(state, move |engine| {
            Scratchpad::restore(engine, &variables, &functions).into_pad()
        })
    }

    /// The whole mount: selection, resolution, compatibility, assembly, engine, prompt, tools and runner. Nothing is
    /// mounted nor registered when any step fails.
    fn mount(
        self,
        state: SessionState,
        make_pad: impl FnOnce(Arc<ScratchpadEngine>) -> Scratchpad,
    ) -> Result<TurnRunner<P, C, S>, ToolsetsError> {
        let Self { mut parts, strategy } = self;
        let limits = sandbox_limits(&parts.definition);
        let selected = select(&parts);
        let resolved = parts.context.resolve(defaults(&selected))?;
        check(&parts, &selected)?;
        let assembled = assemble(&selected, &parts.capabilities, &resolved, &limits);
        if let Some(failure) = assembled.failures().first() {
            return Err(copied(failure));
        }
        let prompt = render_prompt(parts.definition.prompt(), &resolved, &parts.meta)?;
        let (engine, edits) = build_engine(
            &mut parts,
            assembled.into_presentation(),
            &resolved,
            &state,
            &limits,
        )?;
        let context = SegmentContext::new(
            prompt,
            vec![rhai_pad_definition(), skill_definition()],
            ModelSnapshot::new(parts.profile.model().to_owned(), parts.profile.replay()),
        );
        let config = turn_config(&mut parts, &limits);
        let builtin = builtin_rhai_pad_skill(&limits)?;
        #[cfg(feature = "embedder")]
        let skill_index = parts.skill_index.take();
        let Parts {
            meta,
            store,
            provider,
            profile,
            redactor,
            ..
        } = parts;
        let pad = make_pad(Arc::clone(&engine));
        #[cfg_attr(
            not(feature = "embedder"),
            expect(
                unused_mut,
                reason = "the semantic index is only applied to the tool under the embedder feature"
            )
        )]
        let mut tool = SkillTool::new(
            presented_skills(&selected),
            builtin,
            resolved,
            meta,
            limits.render_cap_chars(),
            Arc::clone(&redactor),
        )?;
        #[cfg(feature = "embedder")]
        if let Some(index) = skill_index {
            tool = tool.with_semantic_index(index);
        }
        let mut runner = TurnRunner::new(provider, strategy, profile, context, pad, store, state, config);
        let _registered =
            runner
                .with_native_tool(Arc::new(tool))
                .map_err(|error| ToolsetsError::InvalidToolset {
                    name: "skill".to_owned(),
                    reason: "the runner refused the skill tool",
                    detail: error.to_string(),
                })?;
        if let Some(cell) = edits {
            let _wired = runner.with_session_edits(cell);
        }
        Ok(runner)
    }
}

/// The toolsets the session runs: the ones of the provided list whose name the selection of the context and of the
/// definition keeps.
fn select<P, S>(parts: &Parts<P, S>) -> Vec<Toolset> {
    let names = select_toolsets(&parts.context, &parts.definition);
    let chosen: BTreeSet<&str> = names.names().iter().map(String::as_str).collect();
    parts
        .toolsets
        .iter()
        .filter(|toolset| chosen.contains(toolset.name()))
        .cloned()
        .collect()
}

/// The generic defaults of the selected toolsets, as `(toolset, parameter, value)`, for the resolution.
fn defaults(selected: &[Toolset]) -> Vec<(String, String, Value)> {
    selected
        .iter()
        .flat_map(|toolset| {
            toolset
                .params()
                .iter()
                .filter_map(|(name, declaration)| {
                    declaration
                        .default()
                        .cloned()
                        .map(|value| (toolset.name().to_owned(), name.clone(), value))
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Refuses the mount when the context leaves a gap: every gap with the lookup gate, the role gaps alone without it.
fn check<P, S>(parts: &Parts<P, S>, selected: &[Toolset]) -> Result<(), ToolsetsError> {
    let gaps = if let Some(gate) = &parts.gate {
        check_context(&parts.context, selected, gate)?
    } else {
        let no_type = |_name: &str| Option::<ContextType>::None;
        check_context(&parts.context, selected, &no_type)?
    };
    let with_gate = parts.gate.is_some();
    let issues: Vec<String> = gaps
        .iter()
        .filter(|gap| with_gate || gap.context_type().is_none())
        .map(ToString::to_string)
        .collect();
    if issues.is_empty() {
        return Ok(());
    }
    Err(ToolsetsError::Incompatible { issues })
}

/// The scratchpad limits of the session: the sandbox of the definition over the library defaults.
fn sandbox_limits(definition: &AgentDefinition) -> ScratchpadLimits {
    let base = ScratchpadLimits::new();
    let Some(sandbox) = definition.sandbox() else {
        return base;
    };
    let mut limits = base.with_render_cap_chars(sandbox.render_cap_chars());
    limits = sized(
        limits,
        sandbox.max_string_bytes(),
        ScratchpadLimits::with_max_string_bytes,
    );
    limits = sized(
        limits,
        sandbox.max_array_len(),
        ScratchpadLimits::with_max_array_len,
    );
    limits = sized(limits, sandbox.max_map_len(), ScratchpadLimits::with_max_map_len);
    limits
}

/// Applies one sized sandbox limit, keeping the default when the declaration is absent or unsized.
fn sized(
    limits: ScratchpadLimits,
    declared: Option<u64>,
    apply: fn(ScratchpadLimits, usize) -> Option<ScratchpadLimits>,
) -> ScratchpadLimits {
    declared
        .and_then(|bytes| usize::try_from(bytes).ok())
        .and_then(|size| apply(limits, size))
        .unwrap_or(limits)
}

/// The turn configuration of the mounted runner: the host elements given by the chained setters, the session clock,
/// redactor and sink, and a budget derived from the profile when the host gave none.
fn turn_config<P, S>(parts: &mut Parts<P, S>, limits: &ScratchpadLimits) -> TurnConfig {
    let budget = parts.budget.take().unwrap_or_else(|| {
        Budget::new(
            parts.profile.context_size(),
            DEFAULT_PROMPT_TOKENS,
            parts.profile.max_response(),
            u64::try_from(limits.render_cap_chars()).unwrap_or(u64::MAX),
        )
    });
    let mut config = TurnConfig::new(
        Arc::clone(&parts.clock),
        (*parts.redactor).clone(),
        Arc::clone(&parts.sink),
        parts.cancel.clone(),
        budget,
    );
    if let Some(overrun) = parts.overrun {
        config = config.with_overrun(overrun);
    }
    if let Some(max_steps) = parts.max_steps.take() {
        config = config.with_max_steps(max_steps);
    }
    if let Some(turn_lock) = parts.turn_lock.take() {
        config = config.with_turn_lock(turn_lock);
    }
    config
}

/// The scopes of the session Memory levels: built on the user and shared role references of the context.
fn scopes_for(context: &ToolsetContext, id: &SessionId) -> MemoryScopes {
    let references = context.role_references();
    let reference = |role: &str| {
        references
            .iter()
            .find(|(name, _)| name == role)
            .map_or("", |(_, found)| found.as_str())
    };
    MemoryScopes::new(reference("user"), reference("shared"), id)
}

/// Registers one Rhai module under its table name, in a mount registration.
fn register_module(builder: EngineBuilder, name: &'static str, module: Module) -> EngineBuilder {
    builder.with_registration(move |engine| {
        let _module = engine.register_static_module(name, Shared::new(module));
        Ok(())
    })
}

/// Registers the module of one Memory level, when its store was given; the module is then simply absent of the
/// engine, which `modules()` shows.
fn mount_memory<P, S>(
    builder: EngineBuilder,
    parts: &mut Parts<P, S>,
    level: MemoryLevel,
    access: MemoryAccess,
    state: &SessionState,
) -> EngineBuilder {
    let Some(factory) = parts.memory.remove(&level) else {
        return builder;
    };
    let scopes = scopes_for(&parts.context, state.id());
    register_module(builder, memory_module_name(level), factory(scopes, access))
}

/// Mounts one table module whose equipment may be absent: with the module, it is registered; without, it is simply
/// absent of the engine, which `modules()` shows — never silently.
fn option_module(builder: EngineBuilder, name: &'static str, module: Option<Module>) -> EngineBuilder {
    match module {
        Some(module) => register_module(builder, name, module),
        None => builder,
    }
}

/// Runs one host registration (the builder or the configuration stores), when its equipment was given.
fn option_registration(builder: EngineBuilder, taken: Option<Registration>, id: &SessionId) -> EngineBuilder {
    let Some(registration) = taken else {
        return builder;
    };
    let id = id.clone();
    builder.with_registration(move |engine| registration(id.clone(), engine))
}

/// The skills of the selected toolsets, each with its toolset, for the `skill` tool.
fn presented_skills(selected: &[Toolset]) -> Vec<(String, Skill)> {
    selected
        .iter()
        .flat_map(|toolset| {
            toolset
                .skills()
                .values()
                .cloned()
                .map(|skill| (toolset.name().to_owned(), skill))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The engine of a mount and the edits cell of its `session` module, when that module was mounted.
type Mounted = (Arc<ScratchpadEngine>, Option<Arc<SessionEdits>>);

/// Mounts the engine of the session: the exact native modules of the nature table whose equipment was given, beside
/// the presentation of the toolsets, with `session_context()` registered. Returns the shared engine and the edits
/// cell when the `session` module was mounted.
fn build_engine<P, S>(
    parts: &mut Parts<P, S>,
    presentation: Presentation,
    resolved: &ResolvedContext,
    state: &SessionState,
    limits: &ScratchpadLimits,
) -> Result<Mounted, ToolsetsError> {
    let table = native_modules(
        parts.definition.kind(),
        state.parent().is_some(),
        parts.memory.contains_key(&MemoryLevel::Shared),
    );
    let mut builder = ScratchpadEngine::builder(*limits, presentation).with_registration(
        session_context_registration(resolved.clone(), Arc::clone(&parts.redactor)),
    );
    let mut edits = None;
    for module in table {
        let name = module.name();
        builder = match module {
            NativeModule::Todo => register_module(
                builder,
                name,
                todo_module(
                    TodoList::new(),
                    state.id().clone(),
                    Arc::clone(&parts.sink),
                    Arc::clone(&parts.clock),
                ),
            ),
            NativeModule::MemorySession => mount_memory(
                builder,
                parts,
                MemoryLevel::Session,
                MemoryAccess::ReadWrite,
                state,
            ),
            NativeModule::MemoryShared => mount_memory(
                builder,
                parts,
                MemoryLevel::Shared,
                MemoryAccess::ReadWrite,
                state,
            ),
            NativeModule::MemoryUser(access) => {
                mount_memory(builder, parts, MemoryLevel::User, access, state)
            }
            NativeModule::Delegate => {
                let cancel = parts.cancel.clone();
                option_module(
                    builder,
                    name,
                    parts.delegate.take().map(|factory| factory(cancel)),
                )
            }
            NativeModule::Result => option_module(builder, name, parts.collector.take().map(result_module)),
            NativeModule::Session => {
                let cell = Arc::new(SessionEdits::new());
                edits = Some(Arc::clone(&cell));
                let title = state.title().map(ToOwned::to_owned);
                register_module(builder, name, session_module(cell, move || title.clone()))
            }
            NativeModule::ToolsetBuilder => option_registration(builder, parts.builder.take(), state.id()),
            NativeModule::Contexts | NativeModule::Sessions | NativeModule::Inspect => {
                option_registration(builder, parts.config.take(), state.id())
            }
        };
    }
    let engine = builder.build().map_err(|error| ToolsetsError::InvalidToolset {
        name: "session engine".to_owned(),
        reason: "the session engine failed to build",
        detail: error.to_string(),
    })?;
    Ok((Arc::new(engine), edits))
}

/// Copies one assemble failure out of the assembled result, so that the mount can give it away.
fn copied(error: &ToolsetsError) -> ToolsetsError {
    match error {
        ToolsetsError::InvalidContextType { name, reason } => ToolsetsError::InvalidContextType {
            name: name.clone(),
            reason,
        },
        ToolsetsError::InvalidToolset { name, reason, detail } => ToolsetsError::InvalidToolset {
            name: name.clone(),
            reason,
            detail: detail.clone(),
        },
        ToolsetsError::InvalidSkill { name, reason, known } => ToolsetsError::InvalidSkill {
            name: name.clone(),
            reason,
            known: known.clone(),
        },
        ToolsetsError::InvalidContext { name, reason } => ToolsetsError::InvalidContext {
            name: name.clone(),
            reason,
        },
        #[cfg(feature = "embedder")]
        ToolsetsError::InvalidArgument { name, reason } => ToolsetsError::InvalidArgument {
            name: name.clone(),
            reason,
        },
        #[cfg(feature = "embedder")]
        ToolsetsError::NoIndex => ToolsetsError::NoIndex,
        #[cfg(feature = "embedder")]
        ToolsetsError::Index(message) => ToolsetsError::Index(message.clone()),
        ToolsetsError::SkillTooLarge { name, cap_chars } => ToolsetsError::SkillTooLarge {
            name: name.clone(),
            cap_chars: *cap_chars,
        },
        ToolsetsError::Template { name, reason } => ToolsetsError::Template {
            name: name.clone(),
            reason: reason.clone(),
        },
        ToolsetsError::Incompatible { issues } => ToolsetsError::Incompatible {
            issues: issues.clone(),
        },
        ToolsetsError::Forbidden { rule } => ToolsetsError::Forbidden { rule },
        ToolsetsError::Store(message) => ToolsetsError::Store(message.clone()),
        ToolsetsError::Poisoned => ToolsetsError::Poisoned,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex, PoisonError};

    use serde_json::{Value, json};
    use vynil_core::Semver;

    use crate::agents::{
        AgentDefinition, AgentKind, InMemoryCatalog, InferenceError, InferenceResponse, ModelProfile,
        ProviderSummarizer, ScriptedProvider,
    };
    use crate::clock::{ManualClock, Timestamp};
    use crate::context::DefaultStrategy;
    use crate::delegation::{
        DelegationError, DelegationResult, EventHub, LaunchRequest, ResultCollector, RunRegistry,
        SubagentLauncher, SubagentOutcome,
    };
    use crate::host::SessionHost;
    use crate::modules::{InMemoryMemoryStore, MemoryLevel};
    use crate::runtime::{RHAI_PAD_TOOL, restore_session};
    use crate::scratchpad::{Capabilities, Presentation, ScratchpadEngine, ScratchpadLimits};
    use crate::session::{
        AgentRef, BoundaryKind, CancelHandle, Message, Provenance, RecordingSink, Redactor, SessionId,
        SessionKind, SessionResult, SessionState, SessionStore,
    };
    use crate::toolsets::{
        ConfigStores, ContextLevel, DraftEntry, DraftKind, DraftStore, InMemoryToolsets, ParamDecl, RoleDecl,
        ScriptError, SessionFilter, SessionIndex, SessionMeta, Skill, Toolset, ToolsetContext, ToolsetsError,
        ToolsetsResult,
    };

    type Strategy = DefaultStrategy<ProviderSummarizer<Arc<ScriptedProvider>>>;
    type Reply = Result<InferenceResponse, InferenceError>;

    /// The rendered prompt names the skills and the context, and keeps no braces of the template.
    const TEMPLATE: &str =
        "Skills: {{#each session.skills}}[{{this}}]{{/each}} Cluster: {{context.params.cluster}}.";

    /// A script that renders the presented modules of kind `module`, sorted and comma-joined.
    const MODULES_SCRIPT: &str = "fmt_text(fmt_pluck(modules().filter(|m| m.kind == \"module\"), \"name\"))";

    /// The JSON array of names a mounted module script rendered, as sorted strings.
    fn names(text: &str) -> Vec<String> {
        let parsed: Vec<String> = serde_json::from_str(text.trim()).unwrap_or_else(|error| {
            panic!("the script must render a JSON array of names, got {text}: {error}")
        });
        let mut sorted = parsed;
        sorted.sort();
        sorted
    }

    const RENDER_CAP: u64 = 10_000;

    #[expect(
        clippy::unnecessary_wraps,
        reason = "test helper: scripted replies are results, most of them failures"
    )]
    fn say(text: &str) -> Reply {
        Ok(InferenceResponse::new(
            Message::assistant(text, None, Vec::new()),
            None,
        ))
    }

    fn run_script(id: &str, script: &str) -> Reply {
        call_pad(id, json!({"script": script}))
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "test helper: scripted replies are results"
    )]
    fn call_pad(id: &str, arguments: Value) -> Reply {
        Ok(InferenceResponse::new(
            Message::assistant("", None, vec![crate::ToolCall::new(id, RHAI_PAD_TOOL, arguments)]),
            None,
        ))
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "test helper: scripted replies are results"
    )]
    fn call_skill(id: &str, arguments: Value) -> Reply {
        Ok(InferenceResponse::new(
            Message::assistant("", None, vec![crate::ToolCall::new(id, "skill", arguments)]),
            None,
        ))
    }

    fn profile() -> crate::ResolvedProfile {
        ModelProfile::new("profile-a".to_owned(), "prov".to_owned(), "model".to_owned())
            .with_context_size(100_000)
            .resolve(None)
            .expect("the profile resolves")
    }

    fn version() -> Semver {
        Semver::parse("1.0.0").expect("a sample version must parse")
    }

    /// The `deploy` toolset: one parameter with a default, and the skill `ship`.
    fn deploy_toolset() -> Toolset {
        Toolset::new(
            "deploy".to_owned(),
            "the toolset deploy".to_owned(),
            version(),
            "fn one() { 1 }".to_owned(),
        )
        .expect("a valid toolset builds")
        .with_param(
            ParamDecl::new("namespace".to_owned(), json!({"type": "string"})).with_default(json!("k8s")),
        )
        .expect("a fresh parameter is accepted")
        .with_skill(
            Skill::new(
                "ship".to_owned(),
                "ships the deploy".to_owned(),
                "Ship it.\n".to_owned(),
            )
            .expect("a valid skill builds"),
        )
        .expect("a fresh skill is accepted")
    }

    /// The `ops` toolset: the skill `deploy` with the annex document `queries`.
    fn ops_toolset() -> Toolset {
        Toolset::new(
            "ops".to_owned(),
            "the toolset ops".to_owned(),
            version(),
            "fn ping() { `pong` }".to_owned(),
        )
        .expect("a valid toolset builds")
        .with_skill(
            Skill::new(
                "deploy".to_owned(),
                "deploys the pods".to_owned(),
                "Deploy the app.\n".to_owned(),
            )
            .expect("a valid skill builds")
            .with_annex("queries".to_owned(), "PromQL text".to_owned())
            .expect("a valid annex builds"),
        )
        .expect("a fresh skill is accepted")
    }

    fn context_with(cluster: &str, toolset_names: &[&str]) -> ToolsetContext {
        let mut context =
            ToolsetContext::new("ctx".to_owned(), ContextLevel::Session).expect("a context builds");
        for name in toolset_names {
            context = context
                .with_toolset((*name).to_owned())
                .expect("a toolset name is accepted");
        }
        context
            .with_parameter("cluster".to_owned(), json!(cluster))
            .expect("a plain parameter is accepted")
            .with_role("user".to_owned(), "sebastien".to_owned())
            .expect("a role is accepted")
            .with_role("shared".to_owned(), "company".to_owned())
            .expect("a role is accepted")
    }

    fn meta_for(definition: &AgentDefinition, toolsets: &[Toolset]) -> SessionMeta {
        SessionMeta::new(
            definition.id().to_owned(),
            "0".to_owned(),
            toolsets
                .iter()
                .map(|toolset| (toolset.name().to_owned(), toolset.description().to_owned()))
                .collect(),
            toolsets
                .iter()
                .flat_map(|toolset| toolset.skills().keys().cloned())
                .collect(),
            None,
        )
    }

    fn state_for(session: &str, kind: AgentKind, parent: Option<&str>) -> SessionState {
        let id = SessionId::new(session).expect("a session identifier");
        let state = SessionState::new(
            id,
            AgentRef::new("main-agent", "fp-1"),
            "ctx",
            BTreeMap::from([("deploy".to_owned(), "1.0.0".to_owned())]),
            Timestamp::from_millis(0),
        )
        .with_kind(match kind {
            AgentKind::Work => SessionKind::Work,
            AgentKind::Config => SessionKind::Config,
            AgentKind::Sub => SessionKind::Sub,
        });
        match parent {
            Some(name) => state
                .with_parent(SessionId::new(name).expect("a parent identifier"))
                .expect("the parent is accepted"),
            None => state,
        }
    }

    /// The launcher the tests give to a work registry: it is never launched in these tests.
    struct RefusingLauncher;

    impl SubagentLauncher for RefusingLauncher {
        fn launch(&self, _request: LaunchRequest) -> impl Future<Output = DelegationResult<SubagentOutcome>> {
            std::future::ready(Err(DelegationError::Launch))
        }
    }

    /// A store of states kept as JSON text, shareable between the hosts of one restore.
    #[derive(Clone, Default)]
    struct SharedStore(Arc<Mutex<BTreeMap<SessionId, String>>>);

    impl SessionStore for SharedStore {
        fn load(&self, id: &SessionId) -> impl Future<Output = SessionResult<Option<SessionState>>> + Send {
            let found = self
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(id)
                .cloned();
            async move { found.map(|text| SessionState::from_json(&text)).transpose() }
        }

        fn save(&self, state: &SessionState) -> impl Future<Output = SessionResult<()>> + Send {
            let written = state.to_json();
            let store = Arc::clone(&self.0);
            let id = state.id().clone();
            async move {
                let text = written?;
                let _previous = store
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(id, text);
                Ok(())
            }
        }
    }

    /// No draft is ever read or written by the tests.
    struct NoDrafts;

    impl DraftStore for NoDrafts {
        fn list_drafts(&self) -> impl Future<Output = ToolsetsResult<Vec<DraftEntry>>> + Send {
            std::future::ready(Ok(Vec::new()))
        }

        fn delete_draft(
            &self,
            _kind: DraftKind,
            _name: &str,
        ) -> impl Future<Output = ToolsetsResult<bool>> + Send {
            std::future::ready(Ok(false))
        }

        fn put_type_draft(
            &self,
            _context_type: &crate::ContextType,
        ) -> impl Future<Output = ToolsetsResult<()>> + Send {
            std::future::ready(Ok(()))
        }

        fn get_type_draft(
            &self,
            _name: &str,
        ) -> impl Future<Output = ToolsetsResult<Option<crate::ContextType>>> + Send {
            std::future::ready(Ok(None))
        }
    }

    struct NoIndex;

    impl SessionIndex for NoIndex {
        fn list(
            &self,
            _filter: &SessionFilter,
        ) -> impl Future<Output = SessionResult<Vec<SessionId>>> + Send {
            std::future::ready(Ok(Vec::new()))
        }

        fn script_errors(
            &self,
            _id: &SessionId,
        ) -> impl Future<Output = SessionResult<Vec<ScriptError>>> + Send {
            std::future::ready(Ok(Vec::new()))
        }
    }

    /// One mounted host and the handles the test keeps on what it owns.
    struct Rig {
        store: SharedStore,
        provider: Arc<ScriptedProvider>,
        host: SessionHost<Arc<ScriptedProvider>, Strategy, SharedStore>,
    }

    /// A host for each nature, with the whole equipment its native module table demands.
    fn rig(
        kind: AgentKind,
        session: &str,
        toolsets: Vec<Toolset>,
        context: ToolsetContext,
        script: Vec<Reply>,
    ) -> Rig {
        let mut definition = AgentDefinition::new("main-agent".to_owned(), kind, TEMPLATE.to_owned());
        if kind == AgentKind::Work {
            definition = definition.with_delegable(vec!["worker".to_owned()]);
        }
        let store = SharedStore::default();
        let provider = Arc::new(ScriptedProvider::new(script));
        let clock_dyn: Arc<dyn crate::Clock> = Arc::new(ManualClock::new(Timestamp::from_millis(0)));
        let sink_dyn: Arc<dyn crate::EventSink> = Arc::new(RecordingSink::new());
        let meta = meta_for(&definition, &toolsets);
        let host = SessionHost::new(
            definition,
            context,
            meta,
            toolsets,
            Capabilities::compiled(),
            store.clone(),
            Arc::clone(&provider),
            profile(),
            Arc::clone(&clock_dyn),
            Arc::clone(&sink_dyn),
            Arc::new(Redactor::new()),
        )
        .with_memory_store(MemoryLevel::Session, Arc::new(InMemoryMemoryStore::new()))
        .with_memory_store(MemoryLevel::User, Arc::new(InMemoryMemoryStore::new()));
        let host = match kind {
            AgentKind::Work => {
                let registry = RunRegistry::new(
                    Arc::new(RefusingLauncher),
                    BTreeMap::from([("worker".to_owned(), (json!({"type": "object"}), 0))]),
                    Arc::clone(&sink_dyn),
                    Arc::clone(&clock_dyn),
                    Arc::new(EventHub::new()),
                    SessionId::new(session).expect("a session identifier"),
                )
                .expect("the registry accepts its declared sub-agents");
                host.with_delegate(Arc::new(registry))
            }
            AgentKind::Config => host
                .with_toolset_builder(InMemoryToolsets::new(RENDER_CAP), NoDrafts)
                .with_config_stores(
                    ConfigStores::new(
                        InMemoryCatalog::new(),
                        InMemoryToolsets::new(RENDER_CAP),
                        InMemoryToolsets::new(RENDER_CAP),
                        InMemoryToolsets::new(RENDER_CAP),
                    ),
                    NoIndex,
                    store.clone(),
                ),
            AgentKind::Sub => {
                let collector = ResultCollector::new("worker", &json!({"type": "object"}), 0)
                    .expect("a collector builds");
                host.with_result(Arc::new(collector))
            }
        };
        Rig {
            store,
            provider,
            host,
        }
    }

    fn tool_names(tools: &[Value]) -> Vec<String> {
        tools
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    }

    fn tool_results(
        runner: &crate::TurnRunner<Arc<ScriptedProvider>, Strategy, SharedStore>,
    ) -> Vec<(String, String)> {
        runner
            .state()
            .history()
            .messages()
            .iter()
            .filter_map(|message| match message {
                Message::ToolResult { tool, content, .. } => Some((tool.clone(), content.clone())),
                Message::System { .. }
                | Message::User { .. }
                | Message::Assistant { .. }
                | Message::Boundary { .. }
                | Message::Discarded { .. } => None,
            })
            .collect()
    }

    async fn run(
        runner: &mut crate::TurnRunner<Arc<ScriptedProvider>, Strategy, SharedStore>,
        text: &str,
    ) -> crate::TurnOutput {
        runner
            .run_turn(text, &CancelHandle::new())
            .await
            .expect("the turn must run")
    }

    // --- Scenario: une session montée par la façade est complète pour chaque nature ------------------------------

    /// A work session announces both tools, renders its prompt and mounts exactly the work table.
    #[tokio::test(flavor = "multi_thread")]
    async fn work_session_is_complete() {
        let rig = rig(
            AgentKind::Work,
            "t-work",
            vec![deploy_toolset()],
            context_with("prod", &["deploy"]),
            vec![run_script("c1", MODULES_SCRIPT), say("done")],
        );
        let mut runner = rig
            .host
            .runner(state_for("t-work", AgentKind::Work, None))
            .expect("the mount succeeds");
        let output = run(&mut runner, "go").await;
        assert_eq!(output.response(), "done", "the scripted turn ends on its answer");
        let requests = rig.provider.requests();
        assert_eq!(
            tool_names(requests.first().expect("one request").tools()),
            vec![RHAI_PAD_TOOL.to_owned(), "skill".to_owned()],
            "the request announces the pad tool and the skill tool"
        );
        let prompt = requests.first().expect("one request").system_prompt();
        assert_eq!(
            prompt, "Skills: [ship] Cluster: prod.",
            "the prompt is the rendered template"
        );
        assert!(!prompt.contains("{{"), "no raw template brace reaches the model");
        let (_, modules) = tool_results(&runner).into_iter().next().expect("a script result");
        assert_eq!(
            names(&modules),
            [
                "delegate",
                "deploy",
                "memory_session",
                "memory_user",
                "session",
                "todo"
            ],
            "the mounted modules are exactly the work table beside the toolset, got {modules}"
        );
    }

    /// A configuration session mounts exactly the configuration table, builder stores provided.
    #[tokio::test(flavor = "multi_thread")]
    async fn config_session_is_complete() {
        let rig = rig(
            AgentKind::Config,
            "t-config",
            vec![deploy_toolset()],
            context_with("prod", &["deploy"]),
            vec![run_script("c1", MODULES_SCRIPT), say("done")],
        );
        let mut runner = rig
            .host
            .runner(state_for("t-config", AgentKind::Config, None))
            .expect("the mount succeeds");
        let output = run(&mut runner, "go").await;
        assert_eq!(output.response(), "done");
        let (_, modules) = tool_results(&runner).into_iter().next().expect("a script result");
        assert_eq!(
            names(&modules),
            [
                "contexts",
                "deploy",
                "inspect",
                "memory_session",
                "memory_user",
                "session",
                "sessions",
                "todo",
                "toolset_builder"
            ],
            "the mounted modules are exactly the configuration table beside the toolset, got {modules}"
        );
    }

    /// A sub-agent with a parent mounts exactly the sub-agent table, collector provided.
    #[tokio::test(flavor = "multi_thread")]
    async fn sub_session_is_complete() {
        let rig = rig(
            AgentKind::Sub,
            "t-sub",
            vec![deploy_toolset()],
            context_with("prod", &["deploy"]),
            vec![run_script("c1", MODULES_SCRIPT), say("done")],
        );
        let mut runner = rig
            .host
            .runner(state_for("t-sub", AgentKind::Sub, Some("t-parent")))
            .expect("the mount succeeds");
        let output = run(&mut runner, "go").await;
        assert_eq!(output.response(), "done");
        let (_, modules) = tool_results(&runner).into_iter().next().expect("a script result");
        assert_eq!(
            names(&modules),
            [
                "deploy",
                "memory_session",
                "memory_user",
                "result",
                "session",
                "todo"
            ],
            "the mounted modules are exactly the sub-agent table beside the toolset, got {modules}"
        );
    }

    // --- Scenario: session_context répond dans une session montée ------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn session_context_answers_in_a_mounted_session() {
        let rig = rig(
            AgentKind::Work,
            "t-context",
            vec![deploy_toolset()],
            context_with("prod", &["deploy"]),
            vec![run_script("c1", "session_context()"), say("done")],
        );
        let mut runner = rig
            .host
            .runner(state_for("t-context", AgentKind::Work, None))
            .expect("the mount succeeds");
        let output = run(&mut runner, "go").await;
        assert!(
            matches!(output.outcome(), crate::Outcome::Valid),
            "the turn must end valid, got {:?}",
            output.outcome()
        );
        let (_, content) = tool_results(&runner).into_iter().next().expect("a script result");
        assert!(
            content.contains("cluster") && content.contains("prod"),
            "the shared parameters answer: {content}"
        );
        assert!(
            content.contains("k8s"),
            "the resolved toolset parameters answer: {content}"
        );
    }

    // --- Scenario: chaque élément cité par le skill intégré répond ------------------------------------------------

    #[expect(
        clippy::too_many_lines,
        reason = "one scenario: every element the built-in skill cites is scripted and asserted in one turn"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn every_element_cited_by_the_builtin_skill_answers() {
        let script = vec![
            call_skill("a1", json!({})),
            call_skill("a2", json!({"name": "deploy"})),
            call_skill("a3", json!({"name": "deploy", "document": "queries"})),
            call_skill("a4", json!({"name": "rhai-pad"})),
            run_script("p1", "vars()"),
            run_script("p2", "fmt_text(fmt_pluck(modules(), \"name\"))"),
            run_script("p3", "fmt_text(fmt_pluck(toolsets(), \"name\"))"),
            run_script("p4", "fmt_text(fmt_pluck(skills(), \"name\"))"),
            run_script("p5", "fmt_text(fmt_pluck(find(\"deploy\"), \"kind\"))"),
            run_script("p6", "rules()"),
            run_script("p7", "session_context().params.cluster"),
            run_script(
                "p8",
                "let names = [\"web\", \"api\"];\nfn label(name) { `pod-${name}` }\nnames.map(|n| label(n))",
            ),
            run_script(
                "p9",
                "names.push(\"db\");\nlet labels = names.map(|n| label(n));\nlabels",
            ),
            run_script("p10", "print(\"one\");\n2"),
            run_script("p11", "fmt_text(fmt_pluck(functions(\"global\"), \"path\"))"),
            run_script("p12", "fmt_text(fmt_pluck(functions(\"script\"), \"path\"))"),
            run_script("p13", "fmt_text(fmt_pluck(functions(\"ops\"), \"path\"))"),
            say("done"),
        ];
        let rig = rig(
            AgentKind::Work,
            "t-builtin",
            vec![ops_toolset()],
            context_with("prod", &["ops"]),
            script,
        );
        let mut runner = rig
            .host
            .runner(state_for("t-builtin", AgentKind::Work, None))
            .expect("the mount succeeds");
        let output = run(&mut runner, "go").await;
        assert!(
            matches!(output.outcome(), crate::Outcome::Valid),
            "the turn must end valid, got {:?}",
            output.outcome()
        );
        let results = tool_results(&runner);
        let texts: Vec<&str> = results.iter().map(|(_, text)| text.as_str()).collect();
        let (listing, deploy, annex, builtin) = (texts[0], texts[1], texts[2], texts[3]);
        assert!(
            listing.contains("deploy") && listing.contains("rhai-pad"),
            "the listing names both skills: {listing}"
        );
        assert!(
            deploy.contains("Deploy the app."),
            "the skill text answers: {deploy}"
        );
        assert_eq!(annex.trim(), "PromQL text", "the annex document answers");
        assert!(
            builtin.contains("rhai_pad"),
            "the built-in skill text answers: {builtin}"
        );
        assert_eq!(texts[4].trim(), "[]", "vars() answers on an empty scope");
        assert!(
            texts[5].contains("todo") && texts[5].contains("session"),
            "modules() names the mounted modules: {}",
            texts[5]
        );
        assert!(
            texts[6].contains("ops"),
            "toolsets() names the presented toolset: {}",
            texts[6]
        );
        assert!(
            texts[7].contains("deploy"),
            "skills() names the presented skill: {}",
            texts[7]
        );
        assert!(!texts[8].is_empty(), "find() answers: {}", texts[8]);
        assert!(
            texts[9].contains("Sandbox rules"),
            "rules() gives the sandbox rules: {}",
            texts[9]
        );
        assert_eq!(
            texts[10].trim().trim_matches('"'),
            "prod",
            "session_context() answers in a fn-visible way"
        );
        assert_eq!(
            texts[11].trim(),
            "[\"pod-web\",\"pod-api\"]",
            "the first example of the built-in skill answers as announced"
        );
        assert_eq!(
            texts[12].trim(),
            "[\"pod-web\",\"pod-api\",\"pod-db\"]",
            "the second example keeps the variable and the fn of the first"
        );
        assert_eq!(texts[13], "one\n2", "printed text comes back before the result");
        assert!(
            texts[14].contains("fmt_text"),
            "functions(\"global\") lists the built-in groups: {}",
            texts[14]
        );
        assert!(
            texts[15].contains("label"),
            "functions(\"script\") lists the fn the LLM defined in this session: {}",
            texts[15]
        );
        assert!(
            texts[16].contains("ping"),
            "functions(\"ops\") lists the functions of the named module: {}",
            texts[16]
        );
    }

    // --- Must: un module de la table dont l'équipement manque n'est pas monté, jamais en silence -------------------

    /// A work session mounted without `with_delegate`: the `delegate` module of the work table is absent of the
    /// engine, and nothing cites it to the model.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unequipped_module_is_absent_and_never_cited() {
        let definition = AgentDefinition::new("main-agent".to_owned(), AgentKind::Work, TEMPLATE.to_owned());
        let store = SharedStore::default();
        let provider = Arc::new(ScriptedProvider::new(vec![
            run_script("c1", MODULES_SCRIPT),
            say("done"),
        ]));
        let clock_dyn: Arc<dyn crate::Clock> = Arc::new(ManualClock::new(Timestamp::from_millis(0)));
        let sink_dyn: Arc<dyn crate::EventSink> = Arc::new(RecordingSink::new());
        let toolsets = vec![deploy_toolset()];
        let meta = meta_for(&definition, &toolsets);
        let host = SessionHost::new(
            definition,
            context_with("prod", &["deploy"]),
            meta,
            toolsets,
            Capabilities::compiled(),
            store,
            Arc::clone(&provider),
            profile(),
            Arc::clone(&clock_dyn),
            Arc::clone(&sink_dyn),
            Arc::new(Redactor::new()),
        )
        .with_memory_store(MemoryLevel::Session, Arc::new(InMemoryMemoryStore::new()))
        .with_memory_store(MemoryLevel::User, Arc::new(InMemoryMemoryStore::new()));
        let mut runner = host
            .runner(state_for("t-nodelegate", AgentKind::Work, None))
            .expect("the mount succeeds");
        let output = run(&mut runner, "go").await;
        assert_eq!(
            output.response(),
            "done",
            "the turn runs without the unequipped module"
        );
        let (_, modules) = tool_results(&runner).into_iter().next().expect("a script result");
        assert_eq!(
            names(&modules),
            ["deploy", "memory_session", "memory_user", "session", "todo"],
            "the delegate module of the work table is not mounted, got {modules}"
        );
        let requests = provider.requests();
        let request = requests.first().expect("one request");
        assert!(
            !request.system_prompt().contains("delegate"),
            "the rendered prompt cites no unmounted module: {}",
            request.system_prompt()
        );
        assert!(
            request
                .tools()
                .iter()
                .all(|tool| !tool.to_string().contains("delegate")),
            "no tool definition cites the unmounted module"
        );
    }

    // --- Scenario: un contexte qui ne satisfait pas les exigences refuse le montage --------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unbound_required_role_refuses_the_mount() {
        let demanding = deploy_toolset()
            .with_role(RoleDecl::new("db".to_owned(), true))
            .expect("a fresh role is accepted");
        let rig = rig(
            AgentKind::Work,
            "t-gap",
            vec![demanding],
            context_with("prod", &["deploy"]),
            vec![say("never")],
        );
        let mounted = rig.host.runner(state_for("t-gap", AgentKind::Work, None));
        let error = mounted.expect_err("the mount must be refused");
        assert!(
            matches!(error, ToolsetsError::Incompatible { .. }),
            "the refusal is Incompatible, got {error}"
        );
    }

    // --- Scenario: la restauration par la façade apporte le contexte courant ---------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn restore_brings_the_current_context() {
        let first = rig(
            AgentKind::Work,
            "t-restore",
            vec![deploy_toolset()],
            context_with("prod", &["deploy"]),
            vec![say("one")],
        );
        let mut saved_runner = first
            .host
            .runner(state_for("t-restore", AgentKind::Work, None))
            .expect("the mount succeeds");
        let first_output = run(&mut saved_runner, "go").await;
        assert_eq!(first_output.response(), "one");
        let saved = saved_runner.state().clone();

        let plain = Arc::new(
            ScratchpadEngine::builder(ScratchpadLimits::new(), Presentation::new())
                .build()
                .expect("a plain engine builds"),
        );
        let provenance = Provenance::new(
            saved.agent().fingerprint().to_owned(),
            saved.toolset_versions().clone(),
        );
        let restored = restore_session(&first.store, saved.id(), plain, &provenance)
            .await
            .expect("the session restores");

        let second = rig(
            AgentKind::Work,
            "t-restore",
            vec![deploy_toolset()],
            context_with("staging", &["deploy"]),
            vec![say("two")],
        );
        let mut restored_runner = second.host.restore_runner(restored).expect("the restore mounts");
        let restored_output = run(&mut restored_runner, "go").await;
        assert_eq!(restored_output.response(), "two");
        let requests = second.provider.requests();
        let prompt = requests.first().expect("one request").system_prompt();
        assert!(
            prompt.contains("staging"),
            "the request carries the re-rendered prompt: {prompt}"
        );
        let boundaries: Vec<BoundaryKind> = restored_runner
            .state()
            .segments()
            .iter()
            .map(crate::Segment::boundary)
            .collect();
        assert_eq!(
            boundaries.last().copied(),
            Some(BoundaryKind::Restore),
            "the changed context opens a Restore segment"
        );
    }
}
