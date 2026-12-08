//! Rhai module `watch` of the main agent: place, list and remove the watchers and the timers of its session, within
//! the bounds the host sets (`agent-sessions/delegation#FR-16`, `FR-17`, `FR-18`, `AC-12` to `AC-14`). See
//! `./watch.sdd`.
//!
//! Nothing here performs I/O nor starts a task: every function is synchronous and the time comes from the injected
//! [`Clock`](crate::clock::Clock). The proof [`MainAgent`](super::MainAgent) is the only way to build the module:
//! neither a sub-agent nor the configuration agent has it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rhai::serde::to_dynamic;
use rhai::{Array, Dynamic, EvalAltResult, FuncRegistration, ImmutableString, Map, Module, Position};

use super::error::DelegationError;
use super::module::MainAgent;
use super::sources::{BUILTIN_SOURCES, Timer, TimerSource};
use super::watcher::{Watcher, WatcherAction, WatcherSet};
use crate::clock::{Clock, Timestamp};

/// Longest identifier a watcher or a timer may carry, in characters.
const MAX_IDENTIFIER_CHARS: usize = 64;

// Fixed refusal texts of the module: no value given by a script enters them (watch.sdd, `Raises`).
const EMPTY_ID: &str = "the identifier is empty";
const ID_TOO_LONG: &str = "the identifier is longer than 64 characters";
const ALREADY_IN_USE: &str = "the identifier is already in use";
const UNKNOWN_SOURCE: &str = "the source is unknown";
const PREDICATE_TOO_LONG: &str = "the predicate is too long";
const TEXT_TOO_LONG: &str = "the text is too long";
const PREDICATE_INVALID: &str = "the predicate does not compile as an expression";
const MAX_WATCHERS: &str = "the maximum number of watchers is reached";
const MAX_TIMERS: &str = "the maximum number of timers is reached";
const DELAY_TOO_SHORT: &str = "the delay is shorter than one second";
const PERIOD_TOO_SHORT: &str = "the period is too short";
const OUT_OF_RANGE: &str = "the instant is out of range";
const POISONED: &str = "an internal lock was poisoned";
const LISTING_FAILED: &str = "the listing failed";

/// Bounds the host sets for the `watch` module of one session.
///
/// Built by [`WatchSettings::default`] and chained by value. The numbers count everything a collection holds, restored
/// or placed by the host included. `source` is cumulative: one name per call, for a source the host feeds.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct WatchSettings {
    allow_turn_launch: bool,
    max_watchers: usize,
    max_timers: usize,
    min_period: Duration,
    max_text_chars: usize,
    sources: Vec<String>,
}

impl Default for WatchSettings {
    fn default() -> Self {
        Self {
            allow_turn_launch: false,
            max_watchers: 20,
            max_timers: 20,
            min_period: Duration::from_secs(60),
            max_text_chars: 2_000,
            sources: Vec::new(),
        }
    }
}

impl WatchSettings {
    /// Allows, or refuses, the `launch_on` function of the module.
    #[must_use]
    pub const fn allow_turn_launch(mut self, allow: bool) -> Self {
        self.allow_turn_launch = allow;
        self
    }

    /// The maximum number of watchers the module places.
    #[must_use]
    pub const fn max_watchers(mut self, max: usize) -> Self {
        self.max_watchers = max;
        self
    }

    /// The maximum number of timers the module places.
    #[must_use]
    pub const fn max_timers(mut self, max: usize) -> Self {
        self.max_timers = max;
        self
    }

    /// The shortest period `every` accepts.
    #[must_use]
    pub const fn min_period(mut self, period: Duration) -> Self {
        self.min_period = period;
        self
    }

    /// The longest predicate and text the module accepts, in characters.
    #[must_use]
    pub const fn max_text_chars(mut self, max: usize) -> Self {
        self.max_text_chars = max;
        self
    }

    /// Adds a source name the host feeds, on top of the built-in ones. Cumulative: one call per name.
    #[must_use]
    pub fn source(mut self, name: &str) -> Self {
        self.sources.push(name.to_owned());
        self
    }

    /// Whether the `launch_on` function is allowed.
    #[must_use]
    pub const fn turn_launch_allowed(&self) -> bool {
        self.allow_turn_launch
    }

    /// The maximum number of watchers the module places.
    #[must_use]
    pub const fn watcher_limit(&self) -> usize {
        self.max_watchers
    }

    /// The maximum number of timers the module places.
    #[must_use]
    pub const fn timer_limit(&self) -> usize {
        self.max_timers
    }

    /// The shortest period `every` accepts.
    #[must_use]
    pub const fn minimum_period(&self) -> Duration {
        self.min_period
    }

    /// The longest predicate and text the module accepts, in characters.
    #[must_use]
    pub const fn text_char_limit(&self) -> usize {
        self.max_text_chars
    }

    /// The sources the host declared, beyond the built-in ones.
    #[must_use]
    pub fn sources(&self) -> &[String] {
        &self.sources
    }
}

/// What the functions of `watch` share: the two collections, the clock, the bounds of the host and the gate that
/// makes the count check and the addition of one script atomic against another (watch.sdd, `Must`).
struct WatchShared {
    watchers: Arc<WatcherSet>,
    timers: Arc<TimerSource>,
    clock: Arc<dyn Clock>,
    settings: WatchSettings,
    gate: Mutex<()>,
}

/// Builds the Rhai module `watch` of the main agent.
///
/// `on` places a watcher over the shared set, `launch_on` (only when the settings allow turn launches) places one
/// that requests a turn, `after` and `every` place timers over the shared source, `list` reads the two persisted
/// forms, and `remove` and `remove_timer` withdraw them. The proof `main` is consumed, as by
/// [`delegate_module`](super::delegate_module): it is what lets a work session watch.
#[must_use]
pub fn watch_module(
    main: MainAgent,
    watchers: Arc<WatcherSet>,
    timers: Arc<TimerSource>,
    clock: Arc<dyn Clock>,
    settings: WatchSettings,
) -> Module {
    // The proof is consumed here, as by `delegate_module`: only a work session builds the module.
    #[expect(
        clippy::no_effect_underscore_binding,
        reason = "the binding transfers the ownership of the proof, an effect the lint does not see; `drop` is denied by the harness"
    )]
    let _proof = main;
    let shared = Arc::new(WatchShared {
        watchers,
        timers,
        clock,
        settings,
        gate: Mutex::new(()),
    });
    let mut module = Module::new();
    register_watchers(&mut module, &shared);
    register_timers(&mut module, &shared);
    register_reading(&mut module, &shared);
    module
}

/// Registers `on`, and `launch_on` when the settings allow turn launches.
fn register_watchers(module: &mut Module, shared: &Arc<WatchShared>) {
    let on = Arc::clone(shared);
    let _on = FuncRegistration::new("on")
        .with_params_info(["id: string", "source: string", "predicate: string", "text: string", "()"])
        .with_comments([
            "/// Places a watcher: `id` names it, `source` is the source it observes (a built-in source or one the",
            "/// host declared), `predicate` is a Rhai expression that returns a boolean, and `text` is injected",
            "/// into the next turn when the predicate accepts an event. The predicate is never evaluated here.",
        ])
        .set_into_module(
            module,
            move |id: ImmutableString, source: ImmutableString, predicate: ImmutableString, text: ImmutableString| -> Result<(), Box<EvalAltResult>> {
                place_watcher(
                    &on,
                    id.as_str(),
                    source.as_str(),
                    predicate.as_str(),
                    WatcherAction::Inject(text.as_str().to_owned()),
                )
            },
        );
    if shared.settings.turn_launch_allowed() {
        let launch_on = Arc::clone(shared);
        let _launch_on = FuncRegistration::new("launch_on")
            .with_params_info(["id: string", "source: string", "predicate: string", "text: string", "()"])
            .with_comments([
                "/// Places a watcher that asks the host to launch a turn: `id`, `source`, `predicate` and `text`",
                "/// as for `on`; when the predicate accepts an event, the host is asked to launch a turn",
                "/// carrying `text`.",
            ])
            .set_into_module(
                module,
                move |id: ImmutableString, source: ImmutableString, predicate: ImmutableString, text: ImmutableString| -> Result<(), Box<EvalAltResult>> {
                    place_watcher(
                        &launch_on,
                        id.as_str(),
                        source.as_str(),
                        predicate.as_str(),
                        WatcherAction::LaunchTurn(text.as_str().to_owned()),
                    )
                },
            );
    }
}

/// Registers `after` and `every`.
fn register_timers(module: &mut Module, shared: &Arc<WatchShared>) {
    let after = Arc::clone(shared);
    let _after = FuncRegistration::new("after")
        .with_params_info(["id: string", "seconds: int", "()"])
        .with_comments([
            "/// Places a timer `id`, due at the current clock instant plus `seconds` (at least one second).",
            "/// A timer alone notifies nothing: to be told when it fires, place a watcher on the source `timer`,",
            "/// with the predicate `event.data.id == \"<id>\"`; its text is then rendered at the due instant.",
        ])
        .set_into_module(module, move |id: ImmutableString, seconds: i64| {
            place_deadline(&after, id.as_str(), seconds)
        });
    let every = Arc::clone(shared);
    let _every = FuncRegistration::new("every")
        .with_params_info(["id: string", "seconds: int", "()"])
        .with_comments([
            "/// Places a periodic timer `id` of period `seconds`, whose first trigger is the current clock",
            "/// instant plus the period; the period must reach the minimum the host set.",
            "/// A timer alone notifies nothing: to be told when it fires, place a watcher on the source `timer`,",
            "/// with the predicate `event.data.id == \"<id>\"`; its text is then rendered at each trigger.",
        ])
        .set_into_module(module, move |id: ImmutableString, seconds: i64| {
            place_periodic(&every, id.as_str(), seconds)
        });
}

/// Registers `list`, `remove` and `remove_timer`.
fn register_reading(module: &mut Module, shared: &Arc<WatchShared>) {
    let listed = Arc::clone(shared);
    let _list = FuncRegistration::new("list")
        .with_params_info(["Map"])
        .with_comments([
            "/// Renders the two collections: `#{watchers: [...], timers: [...]}`, the persisted forms of the",
            "/// watchers and of the timers of the session.",
        ])
        .set_into_module(module, move || listing(&listed));
    let remove = Arc::clone(shared);
    let _remove = FuncRegistration::new("remove")
        .with_params_info(["id: string", "bool"])
        .with_comments([
            "/// Removes the watcher `id`, a watcher of the session placed by the host included. Renders true",
            "/// when a watcher was removed, false otherwise.",
        ])
        .set_into_module(module, move |id: ImmutableString| -> Result<bool, Box<EvalAltResult>> {
            Ok(remove.watchers.remove(id.as_str()))
        });
    let remove_timer = Arc::clone(shared);
    let _remove_timer = FuncRegistration::new("remove_timer")
        .with_params_info(["id: string", "bool"])
        .with_comments([
            "/// Removes the timer `id`, a timer of the session placed by the host included. Renders true when",
            "/// a timer was removed, false otherwise.",
        ])
        .set_into_module(module, move |id: ImmutableString| {
            remove_timer
                .timers
                .remove(id.as_str())
                .map_err(|_poisoned| Box::new(text_error(POISONED)))
        });
}

/// Wraps a fixed refusal as a Rhai runtime error.
fn text_error(message: &str) -> EvalAltResult {
    EvalAltResult::ErrorRuntime(Dynamic::from(message.to_owned()), Position::NONE)
}

/// Checks the identifier of a watcher or of a timer: non-empty, at most 64 characters.
fn check_identifier(id: &str) -> Result<(), Box<EvalAltResult>> {
    if id.is_empty() {
        return Err(Box::new(text_error(EMPTY_ID)));
    }
    if id.chars().count() > MAX_IDENTIFIER_CHARS {
        return Err(Box::new(text_error(ID_TOO_LONG)));
    }
    Ok(())
}

/// Whether the source is one of the built-in ones or one the host declared in the settings. An empty source is never
/// known, even when the host declared it: it is refused as an unknown source.
fn source_is_known(shared: &WatchShared, source: &str) -> bool {
    if source.is_empty() {
        return false;
    }
    BUILTIN_SOURCES.contains(&source)
        || shared
            .settings
            .sources()
            .iter()
            .any(|declared| declared == source)
}

/// Places a watcher under the gate of the module: the duplicate check, the count check and the addition are one step,
/// so two concurrent scripts cannot exceed the bound nor slip a duplicate past. The refusal texts are the fixed ones
/// of the module: no value given by the script enters them. The predicate is validated by [`Watcher::new`] and never
/// evaluated here.
fn place_watcher(
    shared: &WatchShared,
    id: &str,
    source: &str,
    predicate: &str,
    action: WatcherAction,
) -> Result<(), Box<EvalAltResult>> {
    check_identifier(id)?;
    if !source_is_known(shared, source) {
        return Err(Box::new(text_error(UNKNOWN_SOURCE)));
    }
    let limit = shared.settings.text_char_limit();
    if predicate.chars().count() > limit {
        return Err(Box::new(text_error(PREDICATE_TOO_LONG)));
    }
    let declared = match &action {
        WatcherAction::Inject(text) | WatcherAction::LaunchTurn(text) => text,
    };
    if declared.chars().count() > limit {
        return Err(Box::new(text_error(TEXT_TOO_LONG)));
    }
    let _gate = shared
        .gate
        .lock()
        .map_err(|_poisoned| Box::new(text_error(POISONED)))?;
    let standing = shared.watchers.watchers();
    if standing.iter().any(|held| held.id() == id) {
        return Err(Box::new(text_error(ALREADY_IN_USE)));
    }
    if standing.len() >= shared.settings.watcher_limit() {
        return Err(Box::new(text_error(MAX_WATCHERS)));
    }
    let watcher = Watcher::new(id, source, predicate, action)
        .map_err(|_refused| Box::new(text_error(PREDICATE_INVALID)))?;
    shared
        .watchers
        .add(watcher)
        .map_err(|_refused| Box::new(text_error(ALREADY_IN_USE)))?;
    Ok(())
}

/// Places a deadline timer `id`, due at the clock instant plus `seconds`.
fn place_deadline(shared: &WatchShared, id: &str, seconds: i64) -> Result<(), Box<EvalAltResult>> {
    check_identifier(id)?;
    if seconds < 1 {
        return Err(Box::new(text_error(DELAY_TOO_SHORT)));
    }
    let _gate = shared
        .gate
        .lock()
        .map_err(|_poisoned| Box::new(text_error(POISONED)))?;
    let held = shared
        .timers
        .timers()
        .map_err(|_poisoned| Box::new(text_error(POISONED)))?;
    if held.iter().any(|timer| timer.id() == id) {
        return Err(Box::new(text_error(ALREADY_IN_USE)));
    }
    if held.len() >= shared.settings.timer_limit() {
        return Err(Box::new(text_error(MAX_TIMERS)));
    }
    let seconds = u64::try_from(seconds).map_err(|_negative| Box::new(text_error(DELAY_TOO_SHORT)))?;
    let delay = seconds
        .checked_mul(1_000)
        .ok_or_else(|| Box::new(text_error(OUT_OF_RANGE)))?;
    let due = shared
        .clock
        .now()
        .as_millis()
        .checked_add(delay)
        .ok_or_else(|| Box::new(text_error(OUT_OF_RANGE)))?;
    // The due instant must stay an `i64` of milliseconds so that `list()` keeps rendering integers (watch.sdd,
    // `Raises`): an instant beyond `i64::MAX` milliseconds is refused, not stored.
    if i64::try_from(due).is_err() {
        return Err(Box::new(text_error(OUT_OF_RANGE)));
    }
    shared
        .timers
        .add(Timer::deadline(id, Timestamp::from_millis(due)))
        .map_err(|error| Box::new(timer_error(&error)))?;
    Ok(())
}

/// Places a periodic timer `id` of period `seconds`, whose first trigger is the clock instant plus the period.
fn place_periodic(shared: &WatchShared, id: &str, seconds: i64) -> Result<(), Box<EvalAltResult>> {
    check_identifier(id)?;
    let seconds = u64::try_from(seconds).map_err(|_negative| Box::new(text_error(PERIOD_TOO_SHORT)))?;
    let period = Duration::from_secs(seconds);
    // The period must reach the minimum the host set, and never fall below the one millisecond that
    // `Timer::periodic` refuses: the pathological case of a host setting the minimum period to zero is folded in.
    let minimum = shared.settings.minimum_period();
    if period.as_millis() < minimum.as_millis() || period.as_millis() < 1 {
        return Err(Box::new(text_error(PERIOD_TOO_SHORT)));
    }
    let _gate = shared
        .gate
        .lock()
        .map_err(|_poisoned| Box::new(text_error(POISONED)))?;
    let held = shared
        .timers
        .timers()
        .map_err(|_poisoned| Box::new(text_error(POISONED)))?;
    if held.iter().any(|timer| timer.id() == id) {
        return Err(Box::new(text_error(ALREADY_IN_USE)));
    }
    if held.len() >= shared.settings.timer_limit() {
        return Err(Box::new(text_error(MAX_TIMERS)));
    }
    let period_ms = u64::try_from(period.as_millis()).map_err(|_huge| Box::new(text_error(OUT_OF_RANGE)))?;
    let next = shared
        .clock
        .now()
        .as_millis()
        .checked_add(period_ms)
        .ok_or_else(|| Box::new(text_error(OUT_OF_RANGE)))?;
    // The first trigger must stay an `i64` of milliseconds so that `list()` keeps rendering integers
    // (watch.sdd, `Raises`); the period itself is bounded by it, the trigger being the clock instant plus the period.
    if i64::try_from(next).is_err() {
        return Err(Box::new(text_error(OUT_OF_RANGE)));
    }
    let timer = Timer::periodic(id, period, Timestamp::from_millis(next))
        .map_err(|_refused| Box::new(text_error(PERIOD_TOO_SHORT)))?;
    shared
        .timers
        .add(timer)
        .map_err(|error| Box::new(timer_error(&error)))?;
    Ok(())
}

/// Maps a timer source refusal to a fixed Rhai error: the only refusal left at this point is a duplicate
/// identifier (the empty case was checked before) or a poisoned lock.
fn timer_error(error: &DelegationError) -> EvalAltResult {
    if matches!(error, DelegationError::Poisoned) {
        text_error(POISONED)
    } else {
        text_error(ALREADY_IN_USE)
    }
}

/// The persisted forms of the two collections as Rhai values: `#{watchers: [...], timers: [...]}`.
fn listing(shared: &WatchShared) -> Result<Map, Box<EvalAltResult>> {
    let watchers: Array = shared
        .watchers
        .to_values()
        .iter()
        .map(|value| to_dynamic(value).map_err(|_error| Box::new(text_error(LISTING_FAILED))))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .collect();
    let timers: Array = shared
        .timers
        .to_values()
        .iter()
        .map(|value| to_dynamic(value).map_err(|_error| Box::new(text_error(LISTING_FAILED))))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .collect();
    let mut map = Map::new();
    let _watchers = map.insert("watchers".into(), Dynamic::from(watchers));
    let _timers = map.insert("timers".into(), Dynamic::from(timers));
    Ok(map)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use rhai::{Engine, Module, Shared};
    use serde_json::json;

    use super::{
        ALREADY_IN_USE, DELAY_TOO_SHORT, EMPTY_ID, ID_TOO_LONG, MAX_TIMERS, MAX_WATCHERS, OUT_OF_RANGE,
        PERIOD_TOO_SHORT, PREDICATE_TOO_LONG, TEXT_TOO_LONG, UNKNOWN_SOURCE, WatchSettings, watch_module,
    };
    use crate::agents::{AgentDefinition, AgentKind};
    use crate::clock::{Clock, ManualClock, Timestamp};
    use crate::delegation::{
        EventHub, MainAgent, Timer, TimerSource, WatchEvent, Watcher, WatcherAction, WatcherSet,
    };
    use crate::scratchpad::{
        FunctionEntry, Presentation, PresentedModule, RunEnv, RunOutcome, RunStatus, Scratchpad,
        ScratchpadEngine, ScratchpadLimits,
    };
    use crate::session::{CancelHandle, Redactor};

    /// The instant the manual clocks of these tests stand at.
    const T0: u64 = 1_000;

    /// The proof of a work agent: the only definition that gives one.
    fn work_proof() -> MainAgent {
        let work = AgentDefinition::new("main".to_owned(), AgentKind::Work, "prompt".to_owned());
        MainAgent::from_definition(&work).expect("a work definition gives the proof")
    }

    fn engine_over(module: Module) -> Engine {
        let mut engine = Engine::new();
        let _registered = engine.register_static_module("watch", Arc::new(module));
        engine
    }

    /// The manual clock as the shared clock the module receives.
    fn as_shared_clock(clock: &Arc<ManualClock>) -> Arc<dyn Clock> {
        let concrete: Arc<ManualClock> = Arc::clone(clock);
        concrete
    }

    /// A plain engine over the module, on empty collections and a clock at `T0`.
    fn module_engine(settings: WatchSettings) -> (Arc<WatcherSet>, Arc<TimerSource>, Engine) {
        let watchers = Arc::new(WatcherSet::new());
        let timers = Arc::new(TimerSource::new());
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(Timestamp::from_millis(T0)));
        let engine = engine_over(watch_module(
            work_proof(),
            Arc::clone(&watchers),
            Arc::clone(&timers),
            clock,
            settings,
        ));
        (watchers, timers, engine)
    }

    fn place(engine: &Engine, script: &str) {
        engine
            .eval::<()>(script)
            .unwrap_or_else(|error| panic!("`{script}` must succeed: {error}"));
    }

    fn refusal(engine: &Engine, script: &str) -> String {
        engine
            .eval::<()>(script)
            .expect_err("the script must fail")
            .to_string()
    }

    /// Evaluate `watch::on` for each identifier and count the successful placements.
    fn place_two(engine: &Engine, ids: [&str; 2]) -> usize {
        let mut placed = 0usize;
        for id in ids {
            let script = format!(r#"watch::on("{id}", "timer", "true", "x")"#);
            if engine.eval::<()>(&script).is_ok() {
                placed = placed.saturating_add(1);
            }
        }
        placed
    }

    /// Evaluate `watch::after` for each identifier and count the successful placements.
    fn place_two_timers(engine: &Engine, ids: [&str; 2]) -> usize {
        let mut placed = 0usize;
        for id in ids {
            let script = format!(r#"watch::after("{id}", 60)"#);
            if engine.eval::<()>(&script).is_ok() {
                placed = placed.saturating_add(1);
            }
        }
        placed
    }

    /// The pad engine with the `watch` module presented.
    fn pad_engine(settings: WatchSettings) -> ScratchpadEngine {
        let watchers = Arc::new(WatcherSet::new());
        let timers = Arc::new(TimerSource::new());
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(Timestamp::from_millis(T0)));
        let module = watch_module(work_proof(), watchers, timers, clock, settings);
        let presentation = Presentation::new()
            .with_module(PresentedModule::new("watch", Shared::new(module)).expect("a valid module name"))
            .expect("a distinct module name");
        ScratchpadEngine::builder(ScratchpadLimits::new(), presentation)
            .build()
            .expect("the engine builds")
    }

    async fn run_pad(pad: &Scratchpad, script: &str) -> RunOutcome {
        let redactor = Redactor::new();
        let clock = ManualClock::new(Timestamp::from_millis(0));
        let cancel = CancelHandle::new();
        let env = RunEnv::new("agent", &redactor, &clock);
        pad.run(script, &cancel, &env).await
    }

    // Scenario: poser un watcher et un minuteur
    #[test]
    fn placing_a_watcher_and_a_timer_lists_both() {
        let (watchers, timers, engine) = module_engine(WatchSettings::default());

        place(
            &engine,
            r#"watch::on("w1", "timer", "event.data.id == \"t1\"", "Point"); watch::after("t1", 120)"#,
        );

        let held = watchers.watchers();
        assert_eq!(held.len(), 1, "the set carries exactly `w1`");
        assert_eq!(held[0].id(), "w1", "the watcher carries its identifier");
        assert_eq!(held[0].source(), "timer", "the watcher observes the timer source");

        let scheduled = timers.timers().expect("the timers are readable");
        assert_eq!(scheduled.len(), 1, "the source carries exactly `t1`");
        assert_eq!(scheduled[0].id(), "t1", "the timer carries its identifier");
        assert_eq!(
            scheduled[0].trigger(),
            Timestamp::from_millis(T0 + 120_000),
            "`t1` is due at t0 + 120 s"
        );

        assert_eq!(
            engine
                .eval::<String>("watch::list().watchers[0].id")
                .expect("the listing reads back"),
            "w1",
            "the listing carries the watcher"
        );
        assert_eq!(
            engine
                .eval::<String>("watch::list().timers[0].id")
                .expect("the listing reads back"),
            "t1",
            "the listing carries the timer"
        );
        assert_eq!(
            engine
                .eval::<i64>("watch::list().timers[0].schedule.due")
                .expect("the listing reads back"),
            i64::try_from(T0 + 120_000).expect("the instant fits"),
            "the listing carries the due instant of the timer"
        );
    }

    // Scenario: à l'échéance la notification est injectée
    #[test]
    fn at_the_due_instant_the_notification_is_injected() {
        // The same placements, with the timer source attached to a hub.
        let watchers = Arc::new(WatcherSet::new());
        let timers = Arc::new(TimerSource::new());
        let clock = Arc::new(ManualClock::new(Timestamp::from_millis(T0)));
        let hub = EventHub::new();
        hub.attach_timers(Arc::clone(&timers))
            .expect("the timer source attaches once");
        let engine = engine_over(watch_module(
            work_proof(),
            Arc::clone(&watchers),
            Arc::clone(&timers),
            as_shared_clock(&clock),
            WatchSettings::default(),
        ));
        place(
            &engine,
            r#"watch::on("w1", "timer", "event.data.id == \"t1\"", "Point"); watch::after("t1", 120)"#,
        );

        clock.advance(Duration::from_secs(120));
        timers.tick(clock.now()).expect("the tick succeeds");
        let events = hub.poll().expect("the hub polls");
        assert_eq!(events.len(), 1, "the due timer produces exactly one event");

        let triggered = watchers.evaluate(&events[0]);
        assert_eq!(
            triggered.notifications().len(),
            1,
            "the watcher injects exactly one notification"
        );
        assert!(
            triggered.notifications()[0].text().contains("Point"),
            "the notification carries the declared text: `{}`",
            triggered.notifications()[0].text()
        );
    }

    // Scenario: sans autorisation, launch_on n'existe pas
    #[test]
    fn without_authorization_launch_on_does_not_exist() {
        // The catalog does not present `launch_on` when turn launches are refused; the rest of the module is.
        let engine = pad_engine(WatchSettings::default());
        let presented: Vec<&str> = engine
            .catalog()
            .functions()
            .iter()
            .map(FunctionEntry::path)
            .filter(|path| path.starts_with("watch::"))
            .collect();
        assert!(
            !presented.contains(&"watch::launch_on"),
            "the catalog does not present `launch_on` without authorization: {presented:?}"
        );
        assert!(
            presented.contains(&"watch::on"),
            "the rest of the module is still presented: {presented:?}"
        );

        // The call fails as a function-not-found error and places nothing.
        let (watchers, _timers, plain) = module_engine(WatchSettings::default());
        let error = refusal(&plain, r#"watch::launch_on("w1", "timer", "true", "Point")"#);
        assert!(
            error.contains("Function not found"),
            "the failure is a function-not-found error: `{error}`"
        );
        assert!(watchers.watchers().is_empty(), "the refused call places nothing");
    }

    // Scenario: avec autorisation, le watcher demande un tour
    #[test]
    fn with_authorization_the_watcher_requests_a_turn() {
        let (watchers, _timers, engine) = module_engine(WatchSettings::default().allow_turn_launch(true));

        place(
            &engine,
            r#"watch::launch_on("w1", "timer", "event.data.id == \"t1\"", "wake up")"#,
        );
        assert_eq!(watchers.watchers().len(), 1, "launch_on places the watcher");

        let event = WatchEvent::new("timer", "due", json!({"id": "t1"}), Timestamp::from_millis(T0));
        let triggered = watchers.evaluate(&event);
        assert_eq!(
            triggered.launches(),
            [("w1".to_owned(), "wake up".to_owned())],
            "the accepted event requests a turn with the declared text"
        );
        assert!(
            triggered.notifications().is_empty(),
            "a turn request injects no notification"
        );
    }

    // Scenario: chaque borne refuse sans rien poser
    #[test]
    fn each_bound_refuses_without_placing_anything() {
        let (watchers, timers, engine) = module_engine(
            WatchSettings::default()
                .max_watchers(1)
                .max_timers(1)
                .min_period(Duration::from_secs(60))
                .max_text_chars(10),
        );

        // The host fills both collections directly: its own additions are not bound.
        let host_watcher = Watcher::new(
            "host-watcher",
            "timer",
            "true",
            WatcherAction::Inject("h".to_owned()),
        )
        .expect("the host watcher is valid");
        watchers.add(host_watcher).expect("the host addition is accepted");
        timers
            .add(Timer::deadline("host-timer", Timestamp::from_millis(T0)))
            .expect("the host addition is accepted");

        each_overrun_is_refused_by_its_fixed_text(&engine);

        let held = watchers.watchers();
        assert_eq!(held.len(), 1, "no watcher was placed or removed");
        assert_eq!(held[0].id(), "host-watcher", "the host watcher stands alone");
        let scheduled = timers.timers().expect("the timers are readable");
        assert_eq!(scheduled.len(), 1, "no timer was placed or removed");
        assert_eq!(scheduled[0].id(), "host-timer", "the host timer stands alone");
    }

    // Each call is refused by its own fixed text: the shape checks run before the maximum check, so a full
    // collection does not hide them. No refusal carries a value given by the script.
    fn each_overrun_is_refused_by_its_fixed_text(engine: &Engine) {
        let long_id = "a".repeat(65);
        let long_id_script = format!(r#"watch::on("{long_id}", "timer", "true", "x")"#);
        let cases = [
            (
                r#"watch::on("second-watcher", "timer", "true", "x")"#,
                MAX_WATCHERS,
                vec!["second-watcher"],
            ),
            (
                r#"watch::after("second-timer", 120)"#,
                MAX_TIMERS,
                vec!["second-timer"],
            ),
            (r#"watch::every("every-max", 120)"#, MAX_TIMERS, vec!["every-max"]),
            (
                r#"watch::every("short-period", 59)"#,
                PERIOD_TOO_SHORT,
                vec!["short-period", "59"],
            ),
            (
                r#"watch::after("zero-delay", 0)"#,
                DELAY_TOO_SHORT,
                vec!["zero-delay"],
            ),
            (
                r#"watch::on("long-text", "timer", "true", "elevenchars")"#,
                TEXT_TOO_LONG,
                vec!["long-text", "elevenchars"],
            ),
            (
                r#"watch::on("long-predicate", "timer", "elevenchars", "x")"#,
                PREDICATE_TOO_LONG,
                vec!["long-predicate", "elevenchars"],
            ),
            (long_id_script.as_str(), ID_TOO_LONG, vec![long_id.as_str()]),
            (
                r#"watch::on("", "timer", "true", "x")"#,
                EMPTY_ID,
                Vec::<&str>::new(),
            ),
            (
                r#"watch::on("host-src", "inconnue", "true", "x")"#,
                UNKNOWN_SOURCE,
                vec!["inconnue"],
            ),
        ];
        for (script, expected, forbidden) in cases {
            let error = refusal(engine, script);
            assert!(
                error.contains(expected),
                "the refusal of `{script}` is `{error}`, which must carry the fixed text `{expected}`"
            );
            for value in forbidden {
                assert!(
                    !error.contains(value),
                    "the refusal `{error}` must not carry the script value `{value}`"
                );
            }
        }
    }

    // Scenario: les bornes de l'hôte sont celles appliquées
    #[test]
    fn the_hosts_bounds_are_the_ones_applied() {
        let (watchers, timers, engine) = module_engine(
            WatchSettings::default()
                .min_period(Duration::from_secs(1))
                .source("forge"),
        );

        place(
            &engine,
            r#"watch::every("t", 5); watch::on("w", "forge", "true", "x")"#,
        );

        let held = watchers.watchers();
        assert_eq!(held.len(), 1, "the declared source accepts the watcher");
        assert_eq!(held[0].id(), "w", "the watcher carries its identifier");
        assert_eq!(
            held[0].source(),
            "forge",
            "the watcher observes the declared source"
        );
        let scheduled = timers.timers().expect("the timers are readable");
        assert_eq!(
            scheduled.len(),
            1,
            "the host's minimum period accepts `every` at 5 s"
        );
        assert_eq!(scheduled[0].id(), "t", "the timer carries its identifier");
        assert_eq!(
            scheduled[0].trigger(),
            Timestamp::from_millis(T0 + 5_000),
            "the first trigger is the clock instant plus the period"
        );
    }

    // Scenario: les bornes de l'hôte sont celles appliquées (values exactly at the limit are accepted)
    #[test]
    fn values_exactly_at_the_limit_are_accepted() {
        let limit = 4;
        let (watchers, timers, engine) = module_engine(
            WatchSettings::default()
                .max_text_chars(limit)
                .min_period(Duration::from_secs(2)),
        );

        // A 64-character identifier, a text and a predicate of exactly `max` characters, a period equal to the
        // minimum and a delay of one second sit at the limit, not beyond it: each is accepted.
        let identifier = "a".repeat(64);
        let predicate = "true";
        let text = "abcd";
        assert_eq!(
            predicate.chars().count(),
            limit,
            "control: the predicate sits exactly at the limit"
        );
        place(
            &engine,
            &format!(r#"watch::on("{identifier}", "timer", "{predicate}", "{text}")"#),
        );
        place(&engine, r#"watch::after("delay", 1)"#);
        place(&engine, r#"watch::every("period", 2)"#);

        let held = watchers.watchers();
        assert_eq!(held.len(), 1, "the watcher at the limit is placed");
        assert_eq!(held[0].id(), identifier, "the 64-character identifier is kept");
        let scheduled = timers.timers().expect("the timers are readable");
        assert_eq!(scheduled.len(), 2, "the two timers at the limit are placed");
        assert!(
            scheduled.iter().any(|timer| timer.id() == "delay"),
            "the one-second delay is placed"
        );
        assert!(
            scheduled.iter().any(|timer| timer.id() == "period"),
            "the period equal to the minimum is placed"
        );
    }

    // Scenario: un instant au-delà des entiers est refusé
    #[test]
    fn an_instant_beyond_the_integers_is_refused() {
        let (_watchers, timers, engine) = module_engine(WatchSettings::default());

        // `seconds` is small enough that `seconds * 1000` still fits a `u64`, but `t0 + seconds * 1000` goes beyond
        // `i64::MAX` milliseconds: the instant would no longer stay an integer for `list()`.
        let seconds: i64 = 10_000_000_000_000_000;
        let after_error = refusal(&engine, &format!(r#"watch::after("t", {seconds})"#));
        assert!(
            after_error.contains(OUT_OF_RANGE),
            "the deadline beyond the integers is refused: `{after_error}`"
        );
        let every_error = refusal(&engine, &format!(r#"watch::every("u", {seconds})"#));
        assert!(
            every_error.contains(OUT_OF_RANGE),
            "the periodic timer beyond the integers is refused: `{every_error}`"
        );
        assert!(
            timers.timers().expect("the timers are readable").is_empty(),
            "nothing is placed by either refusal"
        );
    }

    // Scenario: retirer
    #[test]
    fn removal_reports_what_was_removed() {
        let (watchers, timers, engine) = module_engine(WatchSettings::default());

        // The watcher is placed by the host: every watcher of the session removes, host placements included.
        let host_watcher = Watcher::new("w1", "timer", "true", WatcherAction::Inject("h".to_owned()))
            .expect("the host watcher is valid");
        watchers.add(host_watcher).expect("the host addition is accepted");
        place(&engine, r#"watch::after("t1", 60)"#);

        assert!(
            engine
                .eval::<bool>(r#"watch::remove("w1")"#)
                .expect("remove succeeds"),
            "the first removal reports true"
        );
        assert!(
            !engine
                .eval::<bool>(r#"watch::remove("w1")"#)
                .expect("remove succeeds"),
            "the second removal reports false"
        );
        assert!(
            engine
                .eval::<bool>(r#"watch::remove_timer("t1")"#)
                .expect("remove_timer succeeds"),
            "the timer removal reports true"
        );
        assert!(watchers.watchers().is_empty(), "the watcher is gone");
        assert!(
            timers.timers().expect("the timers are readable").is_empty(),
            "the timer is gone"
        );
    }

    // Not a Scenario: removing a timer that is not there reports false, as removing an absent watcher does.
    #[test]
    fn removing_an_absent_timer_reports_false() {
        let (_watchers, _timers, engine) = module_engine(WatchSettings::default());
        assert!(
            !engine
                .eval::<bool>(r#"watch::remove_timer("ghost")"#)
                .expect("remove_timer succeeds"),
            "removing a timer that was never placed reports false"
        );
    }

    // Scenario: un doublon est refusé
    #[test]
    fn a_duplicate_identifier_is_refused() {
        let (watchers, _timers, engine) = module_engine(WatchSettings::default());
        place(&engine, r#"watch::on("w1", "timer", "true", "Point")"#);
        let before = watchers.watchers();

        let error = refusal(&engine, r#"watch::on("w1", "mcp", "false", "Autre")"#);
        assert!(
            error.contains(ALREADY_IN_USE),
            "the refusal carries the fixed duplicate text: `{error}`"
        );
        assert!(
            !error.contains("w1"),
            "the duplicate refusal carries no script value, identifier included: `{error}`"
        );
        assert_eq!(watchers.watchers(), before, "the original watcher is unchanged");
    }

    // Scenario: les fonctions sont documentées
    #[test]
    fn every_function_is_documented_and_after_names_the_timer_source() {
        let engine = pad_engine(WatchSettings::default());

        let documented: Vec<&FunctionEntry> = engine
            .catalog()
            .functions()
            .iter()
            .filter(|entry| entry.path().starts_with("watch::"))
            .collect();
        assert!(
            !documented.is_empty(),
            "the functions of the module are listed by the catalog"
        );
        for entry in &documented {
            let doc = entry
                .doc()
                .unwrap_or_else(|| panic!("`{}` has no documentation", entry.path()));
            assert!(!doc.is_empty(), "`{}` has an empty documentation", entry.path());
        }
        let after = documented
            .iter()
            .find(|entry| entry.path() == "watch::after")
            .expect("after is listed");
        assert!(
            after.doc().expect("documented").contains("timer"),
            "the documentation of `after` names the source `timer`"
        );
        for path in ["watch::after", "watch::every"] {
            let entry = documented
                .iter()
                .find(|listed| listed.path() == path)
                .expect("the function is listed");
            assert!(
                entry.doc().expect("documented").contains("event.data.id"),
                "the documentation of `{path}` tells how a watcher catches the timer"
            );
        }
    }

    // Scenario: les fonctions sont documentées (launch_on is documented when it is allowed)
    #[test]
    fn launch_on_is_documented_when_it_is_allowed() {
        let engine = pad_engine(WatchSettings::default().allow_turn_launch(true));
        let entry = engine
            .catalog()
            .functions()
            .iter()
            .find(|listed| listed.path() == "watch::launch_on")
            .expect("launch_on is listed when turn launches are allowed");
        let doc = entry.doc().expect("documented");
        assert!(!doc.is_empty(), "the documentation of `launch_on` is not empty");
        assert!(
            doc.contains("turn"),
            "the documentation of `launch_on` says it asks for a turn: `{doc}`"
        );
    }

    // Scenario: les fonctions sont documentées (lues dans un pad)
    #[tokio::test]
    async fn the_pad_reads_the_functions_of_the_module() {
        let engine = pad_engine(WatchSettings::default());
        let pad = Scratchpad::new(Arc::new(engine));

        let outcome = run_pad(&pad, r#"functions("watch")"#).await;
        assert_eq!(
            outcome.status(),
            RunStatus::Ok,
            "the pad reads the functions of the module: {}",
            outcome.text()
        );
        assert!(
            outcome.text().contains("watch::after"),
            "the listing carries `after`: {}",
            outcome.text()
        );
    }

    // Not a Scenario: the defaults are the documented ones and every setter chains by value.
    #[test]
    fn the_defaults_are_the_documented_ones_and_the_setters_chain() {
        let defaults = WatchSettings::default();
        assert!(
            !defaults.turn_launch_allowed(),
            "turn launches are refused by default"
        );
        assert_eq!(defaults.watcher_limit(), 20, "the default watcher bound");
        assert_eq!(defaults.timer_limit(), 20, "the default timer bound");
        assert_eq!(
            defaults.minimum_period(),
            Duration::from_secs(60),
            "the default minimum period"
        );
        assert_eq!(
            defaults.text_char_limit(),
            2_000,
            "the default text and predicate bound"
        );
        assert!(
            defaults.sources().is_empty(),
            "no source beyond the built-in ones"
        );

        let tuned = WatchSettings::default()
            .allow_turn_launch(true)
            .max_watchers(3)
            .max_timers(4)
            .min_period(Duration::from_secs(5))
            .max_text_chars(50)
            .source("forge")
            .source("pipeline");
        assert!(tuned.turn_launch_allowed(), "the chained allow takes");
        assert_eq!(tuned.watcher_limit(), 3, "the chained watcher bound takes");
        assert_eq!(tuned.timer_limit(), 4, "the chained timer bound takes");
        assert_eq!(
            tuned.minimum_period(),
            Duration::from_secs(5),
            "the chained minimum period takes"
        );
        assert_eq!(tuned.text_char_limit(), 50, "the chained text bound takes");
        assert_eq!(tuned.sources(), ["forge", "pipeline"], "`source` is cumulative");
        assert!(
            defaults.sources().is_empty(),
            "the tuned copy leaves the defaults alone"
        );
    }

    // Not a Scenario: the count check and the addition happen under one gate of the module, so two concurrent
    // scripts cannot exceed the bound (watch.sdd, `Must`). The barrier makes the two scripts start together; the
    // exact interleaving of the gate acquisitions stays up to the scheduler, but the bound holds for any of them.
    #[test]
    fn two_concurrent_scripts_cannot_exceed_the_bound() {
        let watchers = Arc::new(WatcherSet::new());
        let timers = Arc::new(TimerSource::new());
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(Timestamp::from_millis(T0)));
        let module = watch_module(
            work_proof(),
            Arc::clone(&watchers),
            timers,
            clock,
            WatchSettings::default().max_watchers(2),
        );
        let shared_module = Arc::new(module);

        let mut first = Engine::new();
        let _first = first.register_static_module("watch", Arc::clone(&shared_module));
        let mut second = Engine::new();
        let _second = second.register_static_module("watch", Arc::clone(&shared_module));

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (first_placed, second_placed) = std::thread::scope(|scope| {
            let start_a = Arc::clone(&barrier);
            let a = scope.spawn(move || {
                let _waited = start_a.wait();
                place_two(&first, ["a1", "a2"])
            });
            let start_b = Arc::clone(&barrier);
            let b = scope.spawn(move || {
                let _waited = start_b.wait();
                place_two(&second, ["b1", "b2"])
            });
            (
                a.join().expect("the first script thread finished"),
                b.join().expect("the second script thread finished"),
            )
        });
        assert_eq!(
            first_placed + second_placed,
            2,
            "exactly the bound goes through, however the scripts interleave"
        );
        assert_eq!(watchers.watchers().len(), 2, "the set holds exactly the bound");
    }

    // Not a Scenario: the same gate covers the timers (watch.sdd, `Must`). The barrier makes the two scripts start
    // together, but the interleaving of the gate acquisitions stays up to the scheduler: this test is probabilistic
    // evidence that the bound holds, it does not prove the gate is in place — an implementation without the gate
    // could pass it too, should the scheduler happen to serialize the two scripts.
    #[test]
    fn two_concurrent_scripts_cannot_exceed_the_timer_bound() {
        let watchers = Arc::new(WatcherSet::new());
        let timers = Arc::new(TimerSource::new());
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(Timestamp::from_millis(T0)));
        let module = watch_module(
            work_proof(),
            watchers,
            Arc::clone(&timers),
            clock,
            WatchSettings::default().max_timers(2),
        );
        let shared_module = Arc::new(module);

        let mut first = Engine::new();
        let _first = first.register_static_module("watch", Arc::clone(&shared_module));
        let mut second = Engine::new();
        let _second = second.register_static_module("watch", Arc::clone(&shared_module));

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (first_placed, second_placed) = std::thread::scope(|scope| {
            let start_a = Arc::clone(&barrier);
            let a = scope.spawn(move || {
                let _waited = start_a.wait();
                place_two_timers(&first, ["a1", "a2"])
            });
            let start_b = Arc::clone(&barrier);
            let b = scope.spawn(move || {
                let _waited = start_b.wait();
                place_two_timers(&second, ["b1", "b2"])
            });
            (
                a.join().expect("the first script thread finished"),
                b.join().expect("the second script thread finished"),
            )
        });
        assert_eq!(
            first_placed + second_placed,
            2,
            "exactly the timer bound goes through, however the scripts interleave"
        );
        assert_eq!(
            timers.timers().expect("the timers are readable").len(),
            2,
            "the source holds exactly the timer bound"
        );
    }

    // Not a Scenario: a timer identifier already in use is refused, and the standing timer is unchanged.
    #[test]
    fn a_duplicate_timer_identifier_is_refused() {
        let (_watchers, timers, engine) = module_engine(WatchSettings::default());
        place(&engine, r#"watch::after("t1", 60)"#);
        let before = timers.timers().expect("the timers are readable");

        let error = refusal(&engine, r#"watch::after("t1", 120)"#);
        assert!(
            error.contains(ALREADY_IN_USE),
            "the refusal carries the fixed duplicate text: `{error}`"
        );
        assert!(
            !error.contains("t1"),
            "the duplicate refusal carries no script value, identifier included: `{error}`"
        );
        assert_eq!(
            timers.timers().expect("the timers are readable"),
            before,
            "the standing timer is unchanged"
        );
    }

    // Not a Scenario: at the maximum, an identifier already taken is refused as a duplicate, not as the maximum;
    // the duplicate check shares the gate of the maximum, so a concurrent duplicate cannot read the maximum.
    #[test]
    fn a_duplicate_is_refused_as_duplicate_even_at_the_maximum() {
        let (watchers, _timers, engine) = module_engine(WatchSettings::default().max_watchers(1));
        let host_watcher = Watcher::new("w0", "timer", "true", WatcherAction::Inject("h".to_owned()))
            .expect("the host watcher is valid");
        watchers.add(host_watcher).expect("the host addition is accepted");

        // The set stands at the maximum: a new identifier hits the maximum...
        let maximum_error = refusal(&engine, r#"watch::on("w1", "timer", "true", "x")"#);
        assert!(
            maximum_error.contains(MAX_WATCHERS),
            "a new identifier at the maximum is refused as the maximum: `{maximum_error}`"
        );
        // ...while the identifier already taken is refused as a duplicate, never as the maximum.
        let duplicate_error = refusal(&engine, r#"watch::on("w0", "timer", "true", "x")"#);
        assert!(
            duplicate_error.contains(ALREADY_IN_USE),
            "the taken identifier is refused as a duplicate: `{duplicate_error}`"
        );
        assert!(
            !duplicate_error.contains(MAX_WATCHERS),
            "the duplicate is not reported as the maximum: `{duplicate_error}`"
        );
    }

    /// A module engine over empty collections and a clock standing at `millis`, with the minimum period at one
    /// second so that a one-second `every` reaches the range check.
    fn engine_at(millis: i64) -> (Arc<TimerSource>, Engine) {
        let timers = Arc::new(TimerSource::new());
        let instant = Timestamp::from_millis(u64::try_from(millis).expect("the test instant fits a u64"));
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(instant));
        let engine = engine_over(watch_module(
            work_proof(),
            Arc::new(WatcherSet::new()),
            Arc::clone(&timers),
            clock,
            WatchSettings::default().min_period(Duration::from_secs(1)),
        ));
        (timers, engine)
    }

    // Not a Scenario: the integer boundary is exact. A clock at `i64::MAX - 1000` ms places a one-second timer at
    // exactly `i64::MAX`, still an integer; one millisecond further, the same one second lands beyond it and both
    // `after` and `every` refuse it (watch.sdd, `Raises`).
    #[test]
    fn the_integer_boundary_is_exact_for_after_and_every() {
        // The edge: a one-second placement lands exactly at `i64::MAX` and is accepted.
        let (timers, engine) = engine_at(i64::MAX - 1000);
        place(&engine, r#"watch::after("t", 1)"#);
        place(&engine, r#"watch::every("u", 1)"#);
        let scheduled = timers.timers().expect("the timers are readable");
        assert_eq!(scheduled.len(), 2, "the two placements at the edge are accepted");
        let edge = Timestamp::from_millis(u64::try_from(i64::MAX).expect("i64::MAX fits a u64"));
        assert!(
            scheduled.iter().all(|timer| timer.trigger() == edge),
            "the two timers are due at exactly `i64::MAX` milliseconds"
        );

        // One millisecond past the edge: the same one-second delay lands beyond `i64::MAX` and is refused.
        let (past_timers, past_engine) = engine_at(i64::MAX - 999);
        let after_error = refusal(&past_engine, r#"watch::after("t", 1)"#);
        assert!(
            after_error.contains(OUT_OF_RANGE),
            "the deadline one millisecond past the edge is refused: `{after_error}`"
        );
        let every_error = refusal(&past_engine, r#"watch::every("u", 1)"#);
        assert!(
            every_error.contains(OUT_OF_RANGE),
            "the periodic timer one millisecond past the edge is refused: `{every_error}`"
        );
        assert!(
            past_timers.timers().expect("the timers are readable").is_empty(),
            "nothing is placed by either refusal"
        );
    }

    // Not a Scenario: a periodic timer cannot take an identifier a standing deadline already holds, whatever the
    // function that stands; the refusal carries no value of the script.
    #[test]
    fn a_periodic_timer_cannot_take_an_identifier_a_deadline_already_holds() {
        let (_watchers, timers, engine) = module_engine(WatchSettings::default());
        place(&engine, r#"watch::after("t1", 60)"#);
        let before = timers.timers().expect("the timers are readable");

        let error = refusal(&engine, r#"watch::every("t1", 60)"#);
        assert!(
            error.contains(ALREADY_IN_USE),
            "the refusal carries the fixed duplicate text: `{error}`"
        );
        assert!(
            !error.contains("t1"),
            "the duplicate refusal carries no script value, identifier included: `{error}`"
        );
        assert_eq!(
            timers.timers().expect("the timers are readable"),
            before,
            "the standing deadline is unchanged"
        );
    }

    // Not a Scenario: at the maximum, a timer identifier already taken is refused as a duplicate, not as the maximum;
    // the duplicate check shares the gate of the maximum.
    #[test]
    fn a_timer_duplicate_is_refused_as_duplicate_even_at_the_maximum() {
        let (_watchers, timers, engine) = module_engine(
            WatchSettings::default()
                .max_timers(1)
                .min_period(Duration::from_secs(1)),
        );
        timers
            .add(Timer::deadline("host-timer", Timestamp::from_millis(T0)))
            .expect("the host addition is accepted");

        // The source stands at the maximum: a new identifier hits the maximum...
        let maximum_error = refusal(&engine, r#"watch::every("new-one", 60)"#);
        assert!(
            maximum_error.contains(MAX_TIMERS),
            "a new identifier at the maximum is refused as the maximum: `{maximum_error}`"
        );
        // ...while the identifier already taken is refused as a duplicate, never as the maximum.
        let duplicate_error = refusal(&engine, r#"watch::every("host-timer", 60)"#);
        assert!(
            duplicate_error.contains(ALREADY_IN_USE),
            "the taken identifier is refused as a duplicate: `{duplicate_error}`"
        );
        assert!(
            !duplicate_error.contains(MAX_TIMERS),
            "the duplicate is not reported as the maximum: `{duplicate_error}`"
        );
        // `after` takes the same standing identifier: refused as a duplicate too, never as the maximum.
        let after_error = refusal(&engine, r#"watch::after("host-timer", 60)"#);
        assert!(
            after_error.contains(ALREADY_IN_USE),
            "the deadline of the taken identifier is refused as a duplicate: `{after_error}`"
        );
        assert!(
            !after_error.contains(MAX_TIMERS),
            "the deadline duplicate is not reported as the maximum: `{after_error}`"
        );
        assert_eq!(
            timers.timers().expect("the timers are readable").len(),
            1,
            "the host timer stands alone"
        );
    }

    // Not a Scenario: an empty source is unknown even when the host declared it under that empty name.
    #[test]
    fn an_empty_source_is_unknown_even_when_declared() {
        let (watchers, _timers, engine) = module_engine(WatchSettings::default().source(""));
        let error = refusal(&engine, r#"watch::on("w", "", "true", "x")"#);
        assert!(
            error.contains(UNKNOWN_SOURCE),
            "the empty source is refused as unknown: `{error}`"
        );
        assert!(
            watchers.watchers().is_empty(),
            "the refused watcher is not placed"
        );
    }

    // Not a Scenario: the predicate is validated by `Watcher::new` and never evaluated by the module.
    #[test]
    fn a_predicate_that_does_not_compile_is_refused() {
        let (watchers, _timers, engine) = module_engine(WatchSettings::default());

        let error = refusal(&engine, r#"watch::on("bad", "timer", "let x = ;", "x")"#);
        assert!(
            error.contains("does not compile"),
            "the refusal names the invalid predicate: `{error}`"
        );
        assert!(
            watchers.watchers().is_empty(),
            "the refused watcher is not placed"
        );
    }

    // Not a Scenario: on empty collections, the listing renders both keys empty; after a placement, it grows.
    #[test]
    fn an_empty_listing_renders_both_collections() {
        let (_watchers, _timers, engine) = module_engine(WatchSettings::default());

        assert_eq!(
            engine
                .eval::<i64>("watch::list().watchers.len()")
                .expect("the listing succeeds"),
            0,
            "no watcher is listed"
        );
        assert_eq!(
            engine
                .eval::<i64>("watch::list().timers.len()")
                .expect("the listing succeeds"),
            0,
            "no timer is listed"
        );

        place(&engine, r#"watch::after("t1", 60)"#);
        assert_eq!(
            engine
                .eval::<i64>("watch::list().timers.len()")
                .expect("the listing succeeds"),
            1,
            "the placed timer is listed"
        );
    }
}
