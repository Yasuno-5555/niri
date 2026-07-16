//! Rhai ScriptEngine — lightweight scripting for niri-liquid.
//!
//! Scripts receive StateBus events via `on_event(e)` and can call
//! `dispatch()` and `hud()` to interact with the compositor.
//!
//! Scripts run in a sandboxed Rhai environment with configurable permissions.

use std::collections::{HashMap, VecDeque};
use std::mem;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use niri_config::{Action, PresetSize, WorkspaceReference};
use niri_ipc::{ColumnDisplay, SizeChange};
use rhai::{
    module_resolvers::FileModuleResolver, Array, Dynamic, Engine, EvalAltResult, ImmutableString,
    Map, Position, Scope, AST, INT,
};

use crate::liquid::state_bus::LiquidEvent;

/// Per-script permissions.
#[derive(Debug, Clone)]
pub struct ScriptPermissions {
    pub read_state: bool,
    pub dispatch: bool,
    pub hud: bool,
    pub spawn: bool,
    pub filesystem: bool,
    pub render_overlay: bool,
}

impl ScriptPermissions {
    fn denied() -> Self {
        Self {
            read_state: false,
            dispatch: false,
            hud: false,
            spawn: false,
            filesystem: false,
            render_overlay: false,
        }
    }
}

impl Default for ScriptPermissions {
    fn default() -> Self {
        Self {
            read_state: true,
            dispatch: true,
            hud: true,
            spawn: false,
            filesystem: false,
            render_overlay: false,
        }
    }
}

/// A loaded Rhai script.
#[derive(Debug)]
struct LoadedScript {
    name: String,
    ast: AST,
    events: Vec<String>,
    permissions: ScriptPermissions,
}

/// A compositor command emitted by a script.
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptCommand {
    Dispatch {
        script: String,
        action: String,
        allow_spawn: bool,
    },
    Hud {
        script: String,
        message: String,
    },
    Action {
        script: String,
        action: Action,
    },
    ScheduleTimer {
        script: String,
        name: String,
        delay: Duration,
        repeat: bool,
    },
    CancelTimer {
        script: String,
        name: String,
    },
    Output {
        script: String,
        output: String,
        change: ScriptOutputChange,
    },
    WindowEffect {
        script: String,
        window_id: u64,
        parameter: String,
        value: ScriptEffectValue,
    },
    AnimateWindowEffect {
        script: String,
        window_id: u64,
        parameter: String,
        from: f64,
        to: f64,
        duration: Duration,
        easing: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScriptOutputChange {
    Enabled(bool),
    Scale(f64),
    AutoScale,
    Position(i32, i32),
    AutoPosition,
    Mode {
        width: u16,
        height: u16,
        refresh: Option<f64>,
    },
    Vrr {
        enabled: bool,
        on_demand: bool,
    },
    Transform(String),
    MaxBpc(u8),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScriptEffectValue {
    Bool(bool),
    Number(f64),
}

#[derive(Debug, Clone)]
struct ScriptTimer {
    script: String,
    name: String,
    next: Instant,
    interval: Option<Duration>,
}

/// Runtime compositor API passed to three-argument callbacks and named hooks.
#[derive(Debug, Clone, Copy)]
pub struct ScriptContext;

/// Immutable window snapshot with methods that queue actions for its stable window id.
#[derive(Debug, Clone)]
pub struct ScriptWindow {
    data: Map,
}

/// Immutable workspace snapshot.
#[derive(Debug, Clone)]
pub struct ScriptWorkspace {
    data: Map,
}

#[derive(Debug, Clone)]
pub struct ScriptColumn {
    data: Map,
}

/// Immutable output snapshot.
#[derive(Debug, Clone)]
pub struct ScriptOutput {
    data: Map,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowMapPolicy {
    pub accept: bool,
    pub floating: Option<bool>,
    pub focus: Option<bool>,
    pub workspace: Option<String>,
    pub output: Option<String>,
    pub width: Option<PresetSize>,
    pub height: Option<PresetSize>,
    pub full_width: Option<bool>,
}

impl Default for WindowMapPolicy {
    fn default() -> Self {
        Self {
            accept: true,
            floating: None,
            focus: None,
            workspace: None,
            output: None,
            width: None,
            height: None,
            full_width: None,
        }
    }
}

#[derive(Debug)]
struct ApiContext {
    script: String,
    permissions: ScriptPermissions,
    state: Map,
    commands: VecDeque<ScriptCommand>,
    storage: HashMap<String, Map>,
}

impl Default for ApiContext {
    fn default() -> Self {
        Self {
            script: String::new(),
            permissions: ScriptPermissions::denied(),
            state: Map::new(),
            commands: VecDeque::new(),
            storage: HashMap::new(),
        }
    }
}

const MAX_PENDING_COMMANDS: usize = 64;
const MAX_RUNTIME_ERRORS: usize = 64;
const MAX_HUD_MESSAGE_LEN: usize = 512;
const MAX_STORAGE_KEYS: usize = 256;
const MAX_TRACE_LINES: usize = 128;
const MAX_TRACE_LINE_LEN: usize = 512;

fn script_file_mtimes(directory: Option<&Path>) -> HashMap<PathBuf, Option<SystemTime>> {
    let Some(directory) = directory else {
        return HashMap::new();
    };
    let Ok(entries) = std::fs::read_dir(directory) else {
        return HashMap::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "rhai")
        })
        .map(|path| {
            let modified = path
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok();
            (path, modified)
        })
        .collect()
}

/// The Rhai script engine.
pub struct ScriptEngine {
    rhai_engine: Engine,
    scripts: Vec<LoadedScript>,
    script_dir: Option<PathBuf>,
    enabled: bool,
    api_context: Arc<Mutex<ApiContext>>,
    runtime_errors: Mutex<Vec<String>>,
    timers: Mutex<Vec<ScriptTimer>>,
    trace_log: Arc<Mutex<VecDeque<String>>>,
    reload_on_change: bool,
    allow_spawn: bool,
    watched_files: HashMap<PathBuf, Option<SystemTime>>,
    next_watch_check: Instant,
    /// Errors from the last load/reload.
    pub last_errors: Vec<String>,
}

impl ScriptEngine {
    /// Create a new script engine.
    pub fn new(enabled: bool, script_dir: Option<PathBuf>) -> Self {
        let mut rhai_engine = Engine::new();
        // Limit operation count to prevent infinite loops.
        rhai_engine.set_max_operations(10_000);
        if let Some(dir) = &script_dir {
            let mut resolver = FileModuleResolver::new_with_path(dir);
            // Hot reload must observe changes to imported modules too.
            resolver.enable_cache(false);
            rhai_engine.set_module_resolver(resolver);
        }

        let api_context = Arc::new(Mutex::new(ApiContext::default()));
        let trace_log = Arc::new(Mutex::new(VecDeque::new()));

        rhai_engine.register_type_with_name::<ScriptContext>("NiriContext");
        rhai_engine.register_type_with_name::<ScriptWindow>("Window");
        rhai_engine.register_type_with_name::<ScriptWorkspace>("Workspace");
        rhai_engine.register_type_with_name::<ScriptColumn>("Column");
        rhai_engine.register_type_with_name::<ScriptOutput>("Output");

        register_snapshot_properties(&mut rhai_engine);
        register_typed_api(&mut rhai_engine, &api_context);

        let script_trace_context = Arc::clone(&api_context);
        let script_trace_log = Arc::clone(&trace_log);
        rhai_engine.register_fn(
            "trace",
            move |_: ScriptContext, message: ImmutableString| -> bool {
                let script = script_trace_context.lock().unwrap().script.clone();
                if script.is_empty() {
                    return false;
                }
                let message: String = message
                    .replace(['\r', '\n'], " ")
                    .chars()
                    .take(MAX_TRACE_LINE_LEN)
                    .collect();
                info!("rhai[{script}]: {message}");
                let mut lines = script_trace_log.lock().unwrap();
                if lines.len() >= MAX_TRACE_LINES {
                    lines.pop_front();
                }
                lines.push_back(format!("{script}: {message}"));
                true
            },
        );

        let dispatch_context = Arc::clone(&api_context);
        rhai_engine.register_fn("dispatch", move |action: ImmutableString| -> bool {
            let mut context = dispatch_context.lock().unwrap();
            if !context.permissions.dispatch || context.commands.len() >= MAX_PENDING_COMMANDS {
                return false;
            }
            let action = action.trim();
            if action.is_empty() {
                return false;
            }
            let command = ScriptCommand::Dispatch {
                script: context.script.clone(),
                action: action.to_owned(),
                allow_spawn: context.permissions.spawn,
            };
            context.commands.push_back(command);
            true
        });

        let hud_context = Arc::clone(&api_context);
        rhai_engine.register_fn("hud", move |message: ImmutableString| -> bool {
            let mut context = hud_context.lock().unwrap();
            if !context.permissions.hud || context.commands.len() >= MAX_PENDING_COMMANDS {
                return false;
            }
            let message: String = message.chars().take(MAX_HUD_MESSAGE_LEN).collect();
            let command = ScriptCommand::Hud {
                script: context.script.clone(),
                message,
            };
            context.commands.push_back(command);
            true
        });

        let state_context = Arc::clone(&api_context);
        rhai_engine.register_fn("get_state", move || -> Map {
            let context = state_context.lock().unwrap();
            if context.permissions.read_state {
                context.state.clone()
            } else {
                Map::new()
            }
        });

        Self {
            rhai_engine,
            scripts: Vec::new(),
            script_dir,
            enabled,
            api_context,
            runtime_errors: Mutex::new(Vec::new()),
            timers: Mutex::new(Vec::new()),
            trace_log,
            reload_on_change: false,
            allow_spawn: false,
            watched_files: HashMap::new(),
            next_watch_check: Instant::now(),
            last_errors: Vec::new(),
        }
    }

    /// Load all `.rhai` scripts from the configured directory.
    pub fn load_scripts(&mut self) {
        self.scripts.clear();
        self.last_errors.clear();
        self.runtime_errors.lock().unwrap().clear();
        self.timers.lock().unwrap().clear();

        let Some(ref dir) = self.script_dir else {
            return;
        };

        let Ok(entries) = std::fs::read_dir(dir) else {
            self.last_errors
                .push(format!("cannot read script dir: {:?}", dir));
            return;
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map_or(true, |ext| ext != "rhai") {
                continue;
            }

            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string();

            match std::fs::read_to_string(&path) {
                Ok(source) => match self.rhai_engine.compile(&source) {
                    Ok(ast) => {
                        self.scripts.push(LoadedScript {
                            name,
                            ast,
                            events: vec!["*".into()], // Listen to all events by default.
                            permissions: ScriptPermissions {
                                spawn: self.allow_spawn,
                                ..ScriptPermissions::default()
                            },
                        });
                    }
                    Err(err) => {
                        self.last_errors
                            .push(format!("{name}: compile error: {err}"));
                    }
                },
                Err(err) => {
                    self.last_errors.push(format!("{name}: read error: {err}"));
                }
            }
        }

        info!(
            "script engine: loaded {} scripts, {} errors",
            self.scripts.len(),
            self.last_errors.len()
        );
        self.watched_files = script_file_mtimes(self.script_dir.as_deref());
    }

    /// Reload all scripts from disk.
    pub fn reload(&mut self) {
        self.load_scripts();
    }

    pub fn set_reload_on_change(&mut self, enabled: bool) {
        self.reload_on_change = enabled;
        self.watched_files = script_file_mtimes(self.script_dir.as_deref());
        self.next_watch_check = Instant::now() + Duration::from_millis(500);
    }

    pub fn set_allow_spawn(&mut self, enabled: bool) {
        self.allow_spawn = enabled;
    }

    /// Poll script and sibling-module mtimes, reloading at most twice per second.
    pub fn poll_reload_on_change(&mut self) -> bool {
        let now = Instant::now();
        if !self.enabled || !self.reload_on_change || now < self.next_watch_check {
            return false;
        }
        self.next_watch_check = now + Duration::from_millis(500);
        let files = script_file_mtimes(self.script_dir.as_deref());
        if files == self.watched_files {
            return false;
        }
        let previous_scripts = mem::take(&mut self.scripts);
        self.load_scripts();
        if !self.last_errors.is_empty() {
            self.scripts = previous_scripts;
            return false;
        }
        true
    }

    /// Dispatch a StateBus event to all matching scripts' `on_event(e)` callbacks.
    pub fn dispatch_event(&self, event: &LiquidEvent, state: &Map) {
        if !self.enabled {
            return;
        }

        let event_map = event_to_map(event);

        for script in &self.scripts {
            if let LiquidEvent::Timer { script: owner, .. } = event {
                if owner != &script.name {
                    continue;
                }
            }
            let should_run = script.events.iter().any(|e| e == "*")
                || script.events.iter().any(|e| {
                    event_map
                        .get("kind")
                        .map(|k| k.to_string())
                        .map(|s| s == e.as_str())
                        .unwrap_or(false)
                });

            if !should_run {
                continue;
            }

            let command_checkpoint = {
                let mut context = self.api_context.lock().unwrap();
                context.script.clone_from(&script.name);
                context.permissions.clone_from(&script.permissions);
                context.state.clone_from(state);
                context.commands.len()
            };

            let mut scope = Scope::new();
            if script.permissions.read_state {
                scope.push("state", state.clone());
            }

            let named_callback = event_callback_name(event);
            let callback = script
                .ast
                .iter_functions()
                .find(|function| {
                    function.name == named_callback && (1..=3).contains(&function.params.len())
                })
                .map(|function| (named_callback, function.params.len()))
                .or_else(|| {
                    script
                        .ast
                        .iter_functions()
                        .find(|function| {
                            function.name == "on_event" && (1..=3).contains(&function.params.len())
                        })
                        .map(|function| ("on_event", function.params.len()))
                });
            let applies_window_policy = matches!(callback, Some(("on_window_open", _)));

            // Prefer the documented callback form. Scripts written for the earlier prototype,
            // which used top-level `event` statements, continue to work as a fallback.
            let result = match callback {
                Some((name, 1)) => self.rhai_engine.call_fn::<Dynamic>(
                    &mut scope,
                    &script.ast,
                    name,
                    (event_map.clone(),),
                ),
                Some(("on_event", 2)) => self.rhai_engine.call_fn::<Dynamic>(
                    &mut scope,
                    &script.ast,
                    "on_event",
                    (event_map.clone(), state.clone()),
                ),
                Some((name, 2)) => self.rhai_engine.call_fn::<Dynamic>(
                    &mut scope,
                    &script.ast,
                    name,
                    (event_map.clone(), ScriptContext),
                ),
                Some((name, 3)) => self.rhai_engine.call_fn::<Dynamic>(
                    &mut scope,
                    &script.ast,
                    name,
                    (event_map.clone(), state.clone(), ScriptContext),
                ),
                _ => {
                    scope.push("event", event_map.clone());
                    self.rhai_engine
                        .run_ast_with_scope(&mut scope, &script.ast)
                        .map(|()| Dynamic::UNIT)
                }
            };

            match result {
                Ok(result) => {
                    if let Err(error) =
                        apply_event_policy(event, result, applies_window_policy, &self.api_context)
                    {
                        warn!("script {}: policy error: {}", script.name, error);
                        self.record_error(format!("{}: policy error: {error}", script.name));
                        self.api_context
                            .lock()
                            .unwrap()
                            .commands
                            .truncate(command_checkpoint);
                    }
                }
                Err(err) => {
                    warn!("script {}: runtime error: {}", script.name, err);
                    self.record_error(format!("{}: runtime error: {err}", script.name));
                    self.api_context
                        .lock()
                        .unwrap()
                        .commands
                        .truncate(command_checkpoint);
                }
            }

            let mut context = self.api_context.lock().unwrap();
            context.script.clear();
            context.permissions = ScriptPermissions::denied();
            context.state.clear();
        }
    }

    /// Drain commands emitted by scripts, preserving script execution order.
    pub fn take_commands(&self) -> Vec<ScriptCommand> {
        self.api_context
            .lock()
            .unwrap()
            .commands
            .drain(..)
            .collect()
    }

    pub fn schedule_timer(&self, script: String, name: String, delay: Duration, repeat: bool) {
        let mut timers = self.timers.lock().unwrap();
        timers.retain(|timer| timer.script != script || timer.name != name);
        timers.push(ScriptTimer {
            script,
            name,
            next: Instant::now() + delay,
            interval: repeat.then_some(delay),
        });
    }

    pub fn cancel_timer(&self, script: &str, name: &str) {
        self.timers
            .lock()
            .unwrap()
            .retain(|timer| timer.script != script || timer.name != name);
    }

    pub fn take_due_timer_events(&self) -> Vec<LiquidEvent> {
        let now = Instant::now();
        let mut timers = self.timers.lock().unwrap();
        let mut events = Vec::new();
        timers.retain_mut(|timer| {
            if timer.next > now {
                return true;
            }
            events.push(LiquidEvent::Timer {
                script: timer.script.clone(),
                name: timer.name.clone(),
            });
            if let Some(interval) = timer.interval {
                timer.next = now + interval;
                true
            } else {
                false
            }
        });
        events
    }

    /// Run an input policy callback synchronously. Returns whether niri's default handling should
    /// be suppressed. Actions emitted by the callback remain queued for the normal command phase.
    pub fn dispatch_input_policy(&self, callback: &str, event: Map, state: &Map) -> bool {
        if !self.enabled {
            return false;
        }

        let mut consumed = false;
        for script in &self.scripts {
            let Some(arity) = script
                .ast
                .iter_functions()
                .find(|function| {
                    function.name == callback && (1..=3).contains(&function.params.len())
                })
                .map(|function| function.params.len())
            else {
                continue;
            };

            let command_checkpoint = {
                let mut context = self.api_context.lock().unwrap();
                context.script.clone_from(&script.name);
                context.permissions.clone_from(&script.permissions);
                context.state.clone_from(state);
                context.commands.len()
            };

            let mut scope = Scope::new();
            let result = match arity {
                1 => self.rhai_engine.call_fn::<Dynamic>(
                    &mut scope,
                    &script.ast,
                    callback,
                    (event.clone(),),
                ),
                2 => self.rhai_engine.call_fn::<Dynamic>(
                    &mut scope,
                    &script.ast,
                    callback,
                    (event.clone(), ScriptContext),
                ),
                3 => self.rhai_engine.call_fn::<Dynamic>(
                    &mut scope,
                    &script.ast,
                    callback,
                    (event.clone(), state.clone(), ScriptContext),
                ),
                _ => unreachable!(),
            };

            match result.and_then(|result| input_policy_result(result, &self.api_context)) {
                Ok(value) => consumed |= value,
                Err(error) => {
                    warn!("script {}: input policy error: {}", script.name, error);
                    self.record_error(format!("{}: input policy error: {error}", script.name));
                    self.api_context
                        .lock()
                        .unwrap()
                        .commands
                        .truncate(command_checkpoint);
                }
            }

            let mut context = self.api_context.lock().unwrap();
            context.script.clear();
            context.permissions = ScriptPermissions::denied();
            context.state.clear();
        }
        consumed
    }

    pub fn before_window_map(&self, window: Map, state: &Map) -> WindowMapPolicy {
        if !self.enabled {
            return WindowMapPolicy::default();
        }

        let mut policy = WindowMapPolicy::default();
        for script in &self.scripts {
            let Some(arity) = script
                .ast
                .iter_functions()
                .find(|function| {
                    function.name == "before_window_map" && (1..=3).contains(&function.params.len())
                })
                .map(|function| function.params.len())
            else {
                continue;
            };

            let command_checkpoint = {
                let mut context = self.api_context.lock().unwrap();
                context.script.clone_from(&script.name);
                context.permissions.clone_from(&script.permissions);
                context.state.clone_from(state);
                context.commands.len()
            };

            let mut scope = Scope::new();
            let result = match arity {
                1 => self.rhai_engine.call_fn::<Dynamic>(
                    &mut scope,
                    &script.ast,
                    "before_window_map",
                    (window.clone(),),
                ),
                2 => self.rhai_engine.call_fn::<Dynamic>(
                    &mut scope,
                    &script.ast,
                    "before_window_map",
                    (window.clone(), ScriptContext),
                ),
                3 => self.rhai_engine.call_fn::<Dynamic>(
                    &mut scope,
                    &script.ast,
                    "before_window_map",
                    (window.clone(), state.clone(), ScriptContext),
                ),
                _ => unreachable!(),
            };

            match result.and_then(|result| merge_window_map_policy(&mut policy, result)) {
                Ok(()) => {}
                Err(error) => {
                    warn!("script {}: window-map policy error: {}", script.name, error);
                    self.record_error(format!("{}: window-map policy error: {error}", script.name));
                    self.api_context
                        .lock()
                        .unwrap()
                        .commands
                        .truncate(command_checkpoint);
                }
            }

            let mut context = self.api_context.lock().unwrap();
            context.script.clear();
            context.permissions = ScriptPermissions::denied();
            context.state.clear();
        }
        policy
    }

    /// Record an error found while executing a queued compositor command.
    pub fn record_error(&self, error: String) {
        let mut errors = self.runtime_errors.lock().unwrap();
        if errors.last() == Some(&error) {
            return;
        }
        if errors.len() >= MAX_RUNTIME_ERRORS {
            errors.remove(0);
        }
        errors.push(error);
    }

    /// Return list of loaded script names.
    pub fn list_scripts(&self) -> Vec<String> {
        self.scripts.iter().map(|s| s.name.clone()).collect()
    }

    /// Return all errors from the last load.
    pub fn errors(&self) -> Vec<String> {
        let mut errors = self.last_errors.clone();
        errors.extend(self.runtime_errors.lock().unwrap().iter().cloned());
        errors
    }

    pub fn traces(&self) -> Vec<String> {
        self.trace_log.lock().unwrap().iter().cloned().collect()
    }

    /// Check if scripting is enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Number of loaded scripts.
    pub fn script_count(&self) -> usize {
        self.scripts.len()
    }
}

/// Convert a LiquidEvent to a Rhai-compatible map.
fn event_to_map(event: &LiquidEvent) -> rhai::Map {
    let mut map = rhai::Map::new();
    map.insert("kind".into(), event_kind(event).into());

    match event {
        LiquidEvent::MaterialChanged { to } => {
            map.insert("material".into(), to.clone().into());
        }
        LiquidEvent::AnimationProfileChanged { to } => {
            map.insert("profile".into(), to.clone().into());
        }
        LiquidEvent::PerformanceProfileChanged { to } => {
            map.insert("profile".into(), to.clone().into());
        }
        LiquidEvent::FocusChanged { app_id, title } => {
            map.insert("app_id".into(), app_id.clone().unwrap_or_default().into());
            map.insert("title".into(), title.clone().unwrap_or_default().into());
        }
        LiquidEvent::WindowOpened { id, app_id, title } => {
            map.insert("id".into(), (*id as INT).into());
            map.insert("app_id".into(), app_id.clone().unwrap_or_default().into());
            map.insert("title".into(), title.clone().unwrap_or_default().into());
        }
        LiquidEvent::WindowClosed { id, app_id, title } => {
            map.insert("id".into(), (*id as INT).into());
            map.insert("app_id".into(), app_id.clone().unwrap_or_default().into());
            map.insert("title".into(), title.clone().unwrap_or_default().into());
        }
        LiquidEvent::WorkspaceChanged { name } => {
            map.insert("workspace".into(), name.clone().unwrap_or_default().into());
        }
        LiquidEvent::SpecialWorkspaceToggled { name } => {
            map.insert("name".into(), name.clone().into());
        }
        LiquidEvent::SafeModeToggled { active } => {
            map.insert("active".into(), (*active).into());
        }
        LiquidEvent::ActionDispatched { action_id, source } => {
            map.insert("action_id".into(), action_id.clone().into());
            map.insert("source".into(), source.clone().into());
        }
        LiquidEvent::Timer { name, .. } => {
            map.insert("name".into(), name.clone().into());
        }
        _ => {}
    }

    map
}

fn event_kind(event: &LiquidEvent) -> &'static str {
    match event {
        LiquidEvent::MaterialChanged { .. } => "MaterialChanged",
        LiquidEvent::AnimationProfileChanged { .. } => "AnimationProfileChanged",
        LiquidEvent::PerformanceProfileChanged { .. } => "PerformanceProfileChanged",
        LiquidEvent::FocusChanged { .. } => "FocusChanged",
        LiquidEvent::WindowOpened { .. } => "WindowOpened",
        LiquidEvent::WindowClosed { .. } => "WindowClosed",
        LiquidEvent::WorkspaceChanged { .. } => "WorkspaceChanged",
        LiquidEvent::SpecialWorkspaceToggled { .. } => "SpecialWorkspaceToggled",
        LiquidEvent::SafeModeToggled { .. } => "SafeModeToggled",
        LiquidEvent::ConfigReloaded => "ConfigReloaded",
        LiquidEvent::ActionDispatched { .. } => "ActionDispatched",
        LiquidEvent::Timer { .. } => "Timer",
    }
}

fn event_callback_name(event: &LiquidEvent) -> &'static str {
    match event {
        LiquidEvent::WindowOpened { .. } => "on_window_open",
        LiquidEvent::WindowClosed { .. } => "on_window_close",
        LiquidEvent::FocusChanged { .. } => "on_focus_changed",
        LiquidEvent::WorkspaceChanged { .. } => "on_workspace_changed",
        LiquidEvent::ConfigReloaded => "on_config_reloaded",
        LiquidEvent::MaterialChanged { .. } => "on_material_changed",
        LiquidEvent::AnimationProfileChanged { .. } => "on_animation_profile_changed",
        LiquidEvent::PerformanceProfileChanged { .. } => "on_performance_profile_changed",
        LiquidEvent::SpecialWorkspaceToggled { .. } => "on_special_workspace_toggled",
        LiquidEvent::SafeModeToggled { .. } => "on_safe_mode_toggled",
        LiquidEvent::ActionDispatched { .. } => "on_action_dispatched",
        LiquidEvent::Timer { .. } => "on_timer",
    }
}

pub(crate) fn action_event(action: &Action) -> Map {
    fn workspace_reference(reference: &WorkspaceReference) -> Dynamic {
        let mut value = Map::new();
        match reference {
            WorkspaceReference::Id(id) => {
                value.insert("type".into(), "id".into());
                value.insert("value".into(), (*id as INT).into());
            }
            WorkspaceReference::Index(index) => {
                value.insert("type".into(), "index".into());
                value.insert("value".into(), (*index as INT).into());
            }
            WorkspaceReference::Name(name) => {
                value.insert("type".into(), "name".into());
                value.insert("value".into(), name.clone().into());
            }
        }
        value.into()
    }

    fn size_change(change: &SizeChange) -> Dynamic {
        let mut value = Map::new();
        let (kind, amount): (&str, Dynamic) = match change {
            SizeChange::SetFixed(value) => ("set-fixed", (*value as INT).into()),
            SizeChange::SetProportion(value) => ("set-proportion", (*value).into()),
            SizeChange::AdjustFixed(value) => ("adjust-fixed", (*value as INT).into()),
            SizeChange::AdjustProportion(value) => ("adjust-proportion", (*value).into()),
        };
        value.insert("type".into(), kind.into());
        value.insert("value".into(), amount);
        value.into()
    }

    let debug = format!("{action:?}");
    let kind = debug
        .split(['(', '{'])
        .next()
        .unwrap_or(debug.as_str())
        .trim()
        .to_owned();
    let mut args = Map::new();
    match action {
        Action::Quit(skip_confirmation) => {
            args.insert("skip_confirmation".into(), (*skip_confirmation).into());
        }
        Action::Spawn(command) => {
            let command: Array = command.iter().cloned().map(Dynamic::from).collect();
            args.insert("command".into(), command.into());
        }
        Action::SpawnSh(command)
        | Action::SetAnimationProfile(command)
        | Action::SetMaterial(command)
        | Action::ToggleScratchColumn(command) => {
            args.insert("value".into(), command.clone().into());
        }
        Action::FocusColumn(index) | Action::MoveColumnToIndex(index) => {
            args.insert("index".into(), (*index as INT).into());
        }
        Action::FocusWindow(id)
        | Action::CloseWindowById(id)
        | Action::FullscreenWindowById(id)
        | Action::CenterWindowById(id)
        | Action::ToggleWindowFloatingById(id) => {
            args.insert("window_id".into(), (*id as INT).into());
        }
        Action::FocusWorkspace(reference) => {
            args.insert("workspace".into(), workspace_reference(reference));
        }
        Action::MoveWorkspaceToIndex(index) => {
            args.insert("index".into(), (*index as INT).into());
        }
        Action::MoveWorkspaceToIndexByRef { new_idx, reference } => {
            args.insert("index".into(), (*new_idx as INT).into());
            args.insert("workspace".into(), workspace_reference(reference));
        }
        Action::MoveWorkspaceToMonitorByRef {
            output_name,
            reference,
        } => {
            args.insert("output".into(), output_name.clone().into());
            args.insert("workspace".into(), workspace_reference(reference));
        }
        Action::SetWorkspaceName(name) => {
            args.insert("name".into(), name.clone().into());
        }
        Action::SetWorkspaceNameByRef { name, reference } => {
            args.insert("name".into(), name.clone().into());
            args.insert("workspace".into(), workspace_reference(reference));
        }
        Action::UnsetWorkSpaceNameByRef(reference) => {
            args.insert("workspace".into(), workspace_reference(reference));
        }
        Action::MoveWindowToWorkspace(reference, focus)
        | Action::MoveColumnToWorkspace(reference, focus) => {
            args.insert("workspace".into(), workspace_reference(reference));
            args.insert("focus".into(), (*focus).into());
        }
        Action::MoveWindowToWorkspaceById {
            window_id,
            reference,
            focus,
        } => {
            args.insert("window_id".into(), (*window_id as INT).into());
            args.insert("workspace".into(), workspace_reference(reference));
            args.insert("focus".into(), (*focus).into());
        }
        Action::FocusMonitor(output)
        | Action::MoveWindowToMonitor(output)
        | Action::MoveColumnToMonitor(output)
        | Action::MoveWorkspaceToMonitor(output) => {
            args.insert("output".into(), output.clone().into());
        }
        Action::MoveWindowToMonitorById { id, output } => {
            args.insert("window_id".into(), (*id as INT).into());
            args.insert("output".into(), output.clone().into());
        }
        Action::SetWindowWidth(change)
        | Action::SetWindowHeight(change)
        | Action::SetColumnWidth(change) => {
            args.insert("change".into(), size_change(change));
        }
        Action::SetWindowWidthById { id, change } | Action::SetWindowHeightById { id, change } => {
            args.insert("window_id".into(), (*id as INT).into());
            args.insert("change".into(), size_change(change));
        }
        Action::SetColumnDisplay(display) => {
            let display = match display {
                ColumnDisplay::Normal => "normal",
                ColumnDisplay::Tabbed => "tabbed",
            };
            args.insert("display".into(), display.into());
        }
        _ => {}
    }

    let mut event = Map::new();
    event.insert("kind".into(), kind.into());
    event.insert("debug".into(), debug.into());
    event.insert("args".into(), args.into());
    event
}

fn enqueue_action(context: &Arc<Mutex<ApiContext>>, action: Action) -> bool {
    let mut context = context.lock().unwrap();
    if !context.permissions.dispatch || context.commands.len() >= MAX_PENDING_COMMANDS {
        return false;
    }
    let script = context.script.clone();
    context
        .commands
        .push_back(ScriptCommand::Action { script, action });
    true
}

fn enqueue_actions(context: &Arc<Mutex<ApiContext>>, actions: Vec<Action>) -> bool {
    let mut context = context.lock().unwrap();
    if !context.permissions.dispatch
        || actions.is_empty()
        || actions.len() > MAX_PENDING_COMMANDS.saturating_sub(context.commands.len())
        || (!context.permissions.spawn
            && actions
                .iter()
                .any(|action| matches!(action, Action::Spawn(_) | Action::SpawnSh(_))))
    {
        return false;
    }
    let script = context.script.clone();
    context
        .commands
        .extend(actions.into_iter().map(|action| ScriptCommand::Action {
            script: script.clone(),
            action,
        }));
    true
}

fn enqueue_dispatch(context: &Arc<Mutex<ApiContext>>, action: String) -> bool {
    let mut context = context.lock().unwrap();
    if !context.permissions.dispatch
        || context.commands.len() >= MAX_PENDING_COMMANDS
        || action.trim().is_empty()
    {
        return false;
    }
    let script = context.script.clone();
    let allow_spawn = context.permissions.spawn;
    context.commands.push_back(ScriptCommand::Dispatch {
        script,
        action,
        allow_spawn,
    });
    true
}

fn input_policy_result(
    result: Dynamic,
    context: &Arc<Mutex<ApiContext>>,
) -> Result<bool, Box<EvalAltResult>> {
    if result.is_unit() {
        return Ok(false);
    }
    if result.is::<bool>() {
        return Ok(result.cast::<bool>());
    }
    if result.is::<ImmutableString>() {
        let action = result.cast::<ImmutableString>().into_owned();
        return Ok(enqueue_dispatch(context, action));
    }
    if let Some(policy) = result.try_cast::<Map>() {
        let consume = policy_bool(&policy, "consume")
            .map_err(eval_runtime_error)?
            .unwrap_or_else(|| policy.contains_key("action"));
        if let Some(action) = policy_string(&policy, "action").map_err(eval_runtime_error)? {
            enqueue_dispatch(context, action);
        }
        return Ok(consume);
    }

    Err(eval_runtime_error(
        "input policy must return (), bool, an action string, or a map".into(),
    ))
}

fn eval_runtime_error(message: String) -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorRuntime(message.into(), Position::NONE))
}

fn apply_event_policy(
    event: &LiquidEvent,
    result: Dynamic,
    enabled: bool,
    context: &Arc<Mutex<ApiContext>>,
) -> Result<(), String> {
    if !enabled {
        return Ok(());
    }
    let LiquidEvent::WindowOpened { id, .. } = event else {
        return Ok(());
    };

    if result.is::<bool>() {
        if !result.cast::<bool>() {
            enqueue_action(context, Action::CloseWindowById(*id));
        }
        return Ok(());
    }

    let Some(policy) = result.try_cast::<Map>() else {
        return Ok(());
    };

    let current = snapshot_maps(context, "windows")
        .into_iter()
        .find(|window| map_int(window, "id") == *id as INT)
        .unwrap_or_default();

    if let Some(focus) = policy_bool(&policy, "focus")? {
        if focus {
            enqueue_action(context, Action::FocusWindow(*id));
        }
    }
    if let Some(floating) = policy_bool(&policy, "floating")? {
        let action = if floating {
            Action::MoveWindowToFloatingById(*id)
        } else {
            Action::MoveWindowToTilingById(*id)
        };
        enqueue_action(context, action);
    }
    if let Some(fullscreen) = policy_bool(&policy, "fullscreen")? {
        if fullscreen != map_bool(&current, "fullscreen") {
            enqueue_action(context, Action::FullscreenWindowById(*id));
        }
    }
    if let Some(urgent) = policy_bool(&policy, "urgent")? {
        let action = if urgent {
            Action::SetWindowUrgent(*id)
        } else {
            Action::UnsetWindowUrgent(*id)
        };
        enqueue_action(context, action);
    }
    if let Some(workspace) = policy_string(&policy, "workspace")? {
        enqueue_action(
            context,
            Action::MoveWindowToWorkspaceById {
                window_id: *id,
                reference: WorkspaceReference::Name(workspace),
                focus: false,
            },
        );
    }
    if let Some(output) = policy_string(&policy, "output")? {
        enqueue_action(context, Action::MoveWindowToMonitorById { id: *id, output });
    }
    for (key, width) in [("width", true), ("height", false)] {
        if let Some(value) = policy_string(&policy, key)? {
            let change = SizeChange::from_str(&value).map_err(str::to_owned)?;
            let action = if width {
                Action::SetWindowWidthById { id: *id, change }
            } else {
                Action::SetWindowHeightById { id: *id, change }
            };
            enqueue_action(context, action);
        }
    }

    Ok(())
}

fn merge_window_map_policy(
    policy: &mut WindowMapPolicy,
    result: Dynamic,
) -> Result<(), Box<EvalAltResult>> {
    if result.is_unit() {
        return Ok(());
    }
    if result.is::<bool>() {
        policy.accept = result.cast::<bool>();
        return Ok(());
    }
    let Some(map) = result.try_cast::<Map>() else {
        return Err(eval_runtime_error(
            "before_window_map must return (), bool, or a policy map".into(),
        ));
    };

    for (key, target) in [
        ("floating", &mut policy.floating),
        ("focus", &mut policy.focus),
        ("full_width", &mut policy.full_width),
    ] {
        if let Some(value) = policy_bool(&map, key).map_err(eval_runtime_error)? {
            *target = Some(value);
        }
    }
    if let Some(value) = policy_bool(&map, "accept").map_err(eval_runtime_error)? {
        policy.accept = value;
    }
    if let Some(value) = policy_string(&map, "workspace").map_err(eval_runtime_error)? {
        policy.workspace = Some(value);
    }
    if let Some(value) = policy_string(&map, "output").map_err(eval_runtime_error)? {
        policy.output = Some(value);
    }
    if let Some(value) = map.get("width") {
        policy.width = Some(parse_preset_size(value)?);
    }
    if let Some(value) = map.get("height") {
        policy.height = Some(parse_preset_size(value)?);
    }
    Ok(())
}

fn parse_preset_size(value: &Dynamic) -> Result<PresetSize, Box<EvalAltResult>> {
    if let Some(value) = value.clone().try_cast::<INT>() {
        let value = i32::try_from(value)
            .map_err(|_| eval_runtime_error("fixed size is outside the i32 range".into()))?;
        return Ok(PresetSize::Fixed(value));
    }
    if let Some(value) = value.clone().try_cast::<rhai::FLOAT>() {
        if value.is_finite() && value > 0.0 {
            return Ok(PresetSize::Proportion(value));
        }
        return Err(eval_runtime_error(
            "proportional size must be finite and positive".into(),
        ));
    }
    if let Some(value) = value.clone().try_cast::<ImmutableString>() {
        return match SizeChange::from_str(value.as_str())
            .map_err(|error| eval_runtime_error(format!("invalid window-map size: {error}")))?
        {
            SizeChange::SetFixed(value) => Ok(PresetSize::Fixed(value)),
            SizeChange::SetProportion(value) => Ok(PresetSize::Proportion(value / 100.0)),
            _ => Err(eval_runtime_error(
                "relative sizes are not valid before mapping".into(),
            )),
        };
    }
    Err(eval_runtime_error(
        "window-map size must be an integer, proportion, or size string".into(),
    ))
}

fn policy_bool(policy: &Map, key: &str) -> Result<Option<bool>, String> {
    let Some(value) = policy.get(key) else {
        return Ok(None);
    };
    value
        .clone()
        .try_cast::<bool>()
        .map(Some)
        .ok_or_else(|| format!("window policy '{key}' must be a boolean"))
}

fn policy_string(policy: &Map, key: &str) -> Result<Option<String>, String> {
    let Some(value) = policy.get(key) else {
        return Ok(None);
    };
    value
        .clone()
        .try_cast::<ImmutableString>()
        .map(|value| Some(value.into_owned()))
        .ok_or_else(|| format!("window policy '{key}' must be a string"))
}

fn register_snapshot_properties(engine: &mut Engine) {
    macro_rules! getter {
        ($type:ty, $name:literal, $method:ident) => {
            engine.register_get($name, |value: &mut $type| value.$method())
        };
    }

    getter!(ScriptWindow, "id", id);
    getter!(ScriptWindow, "title", title);
    getter!(ScriptWindow, "app_id", app_id);
    getter!(ScriptWindow, "pid", pid);
    getter!(ScriptWindow, "workspace_id", workspace_id);
    getter!(ScriptWindow, "output", output);
    getter!(ScriptWindow, "focused", focused);
    getter!(ScriptWindow, "floating", floating);
    getter!(ScriptWindow, "urgent", urgent);
    getter!(ScriptWindow, "fullscreen", fullscreen);
    getter!(ScriptWindow, "width", width);
    getter!(ScriptWindow, "height", height);
    getter!(ScriptWindow, "column_index", column_index);
    getter!(ScriptWindow, "tile_index", tile_index);

    getter!(ScriptWorkspace, "id", id);
    getter!(ScriptWorkspace, "index", index);
    getter!(ScriptWorkspace, "name", name);
    getter!(ScriptWorkspace, "output", output);
    getter!(ScriptWorkspace, "active", active);
    getter!(ScriptWorkspace, "focused", focused);
    getter!(ScriptWorkspace, "urgent", urgent);
    getter!(ScriptWorkspace, "window_ids", window_ids);

    getter!(ScriptColumn, "id", id);
    getter!(ScriptColumn, "workspace_id", workspace_id);
    getter!(ScriptColumn, "index", index);
    getter!(ScriptColumn, "output", output);
    getter!(ScriptColumn, "width", width);
    getter!(ScriptColumn, "focused", focused);
    getter!(ScriptColumn, "window_ids", window_ids);

    getter!(ScriptOutput, "name", name);
    getter!(ScriptOutput, "width", width);
    getter!(ScriptOutput, "height", height);
    getter!(ScriptOutput, "scale", scale);
    getter!(ScriptOutput, "focused", focused);
    getter!(ScriptOutput, "workspace", workspace);
}

fn register_typed_api(engine: &mut Engine, context: &Arc<Mutex<ApiContext>>) {
    let windows_context = Arc::clone(context);
    engine.register_fn("windows", move |_: ScriptContext| -> Array {
        snapshot_maps(&windows_context, "windows")
            .into_iter()
            .map(|data| Dynamic::from(ScriptWindow { data }))
            .collect()
    });

    let workspaces_context = Arc::clone(context);
    engine.register_fn("workspaces", move |_: ScriptContext| -> Array {
        snapshot_maps(&workspaces_context, "workspaces")
            .into_iter()
            .map(|data| Dynamic::from(ScriptWorkspace { data }))
            .collect()
    });

    let outputs_context = Arc::clone(context);
    engine.register_fn("outputs", move |_: ScriptContext| -> Array {
        snapshot_maps(&outputs_context, "outputs")
            .into_iter()
            .map(|data| Dynamic::from(ScriptOutput { data }))
            .collect()
    });

    let columns_context = Arc::clone(context);
    engine.register_fn("columns", move |_: ScriptContext| -> Array {
        snapshot_maps(&columns_context, "columns")
            .into_iter()
            .map(|data| Dynamic::from(ScriptColumn { data }))
            .collect()
    });

    let column_context = Arc::clone(context);
    engine.register_fn(
        "column",
        move |_: ScriptContext, workspace_id: INT, index: INT| -> Dynamic {
            snapshot_maps(&column_context, "columns")
                .into_iter()
                .find(|data| {
                    map_int(data, "workspace_id") == workspace_id && map_int(data, "index") == index
                })
                .map(|data| Dynamic::from(ScriptColumn { data }))
                .unwrap_or(Dynamic::UNIT)
        },
    );

    let focused_column_context = Arc::clone(context);
    engine.register_fn("focused_column", move |_: ScriptContext| -> Dynamic {
        snapshot_maps(&focused_column_context, "columns")
            .into_iter()
            .find(|data| map_bool(data, "focused"))
            .map(|data| Dynamic::from(ScriptColumn { data }))
            .unwrap_or(Dynamic::UNIT)
    });

    for (name, key) in [
        ("materials", "materials"),
        ("animation_profiles", "animation_profiles"),
        ("rule_trace", "rule_trace"),
    ] {
        let context = Arc::clone(context);
        engine.register_fn(name, move |_: ScriptContext| -> Array {
            let context = context.lock().unwrap();
            if !context.permissions.read_state {
                return Array::new();
            }
            context
                .state
                .get(key)
                .cloned()
                .and_then(Dynamic::try_cast::<Array>)
                .unwrap_or_default()
        });
    }

    let window_context = Arc::clone(context);
    engine.register_fn("window", move |_: ScriptContext, id: INT| -> Dynamic {
        snapshot_maps(&window_context, "windows")
            .into_iter()
            .find(|data| map_int(data, "id") == id)
            .map(|data| Dynamic::from(ScriptWindow { data }))
            .unwrap_or(Dynamic::UNIT)
    });

    let focused_context = Arc::clone(context);
    engine.register_fn("focused_window", move |_: ScriptContext| -> Dynamic {
        snapshot_maps(&focused_context, "windows")
            .into_iter()
            .find(|data| map_bool(data, "focused"))
            .map(|data| Dynamic::from(ScriptWindow { data }))
            .unwrap_or(Dynamic::UNIT)
    });

    let workspace_context = Arc::clone(context);
    engine.register_fn(
        "workspace",
        move |_: ScriptContext, name: ImmutableString| -> Dynamic {
            snapshot_maps(&workspace_context, "workspaces")
                .into_iter()
                .find(|data| map_string(data, "name") == name)
                .map(|data| Dynamic::from(ScriptWorkspace { data }))
                .unwrap_or(Dynamic::UNIT)
        },
    );

    let workspace_id_context = Arc::clone(context);
    engine.register_fn("workspace", move |_: ScriptContext, id: INT| -> Dynamic {
        snapshot_maps(&workspace_id_context, "workspaces")
            .into_iter()
            .find(|data| map_int(data, "id") == id)
            .map(|data| Dynamic::from(ScriptWorkspace { data }))
            .unwrap_or(Dynamic::UNIT)
    });

    let output_context = Arc::clone(context);
    engine.register_fn(
        "output",
        move |_: ScriptContext, name: ImmutableString| -> Dynamic {
            snapshot_maps(&output_context, "outputs")
                .into_iter()
                .find(|data| map_string(data, "name") == name)
                .map(|data| Dynamic::from(ScriptOutput { data }))
                .unwrap_or(Dynamic::UNIT)
        },
    );

    register_window_actions(engine, context);
    register_column_actions(engine, context);
    register_compositor_actions(engine, context);
}

fn register_window_actions(engine: &mut Engine, context: &Arc<Mutex<ApiContext>>) {
    macro_rules! window_action {
        ($name:literal, $variant:ident) => {{
            let context = Arc::clone(context);
            engine.register_fn($name, move |window: &mut ScriptWindow| -> bool {
                enqueue_action(&context, Action::$variant(window.id() as u64))
            });
        }};
    }

    window_action!("focus", FocusWindow);
    window_action!("close", CloseWindowById);
    window_action!("toggle_fullscreen", FullscreenWindowById);
    window_action!("center", CenterWindowById);
    window_action!("toggle_floating", ToggleWindowFloatingById);

    let floating_context = Arc::clone(context);
    engine.register_fn(
        "set_floating",
        move |window: &mut ScriptWindow, floating: bool| -> bool {
            let action = if floating {
                Action::MoveWindowToFloatingById(window.id() as u64)
            } else {
                Action::MoveWindowToTilingById(window.id() as u64)
            };
            enqueue_action(&floating_context, action)
        },
    );

    let workspace_context = Arc::clone(context);
    engine.register_fn(
        "move_to_workspace",
        move |window: &mut ScriptWindow, workspace: ImmutableString| -> bool {
            enqueue_action(
                &workspace_context,
                Action::MoveWindowToWorkspaceById {
                    window_id: window.id() as u64,
                    reference: WorkspaceReference::Name(workspace.into_owned()),
                    focus: false,
                },
            )
        },
    );

    let output_context = Arc::clone(context);
    engine.register_fn(
        "move_to_output",
        move |window: &mut ScriptWindow, output: ImmutableString| -> bool {
            enqueue_action(
                &output_context,
                Action::MoveWindowToMonitorById {
                    id: window.id() as u64,
                    output: output.into_owned(),
                },
            )
        },
    );

    for (name, width) in [("set_width", true), ("set_height", false)] {
        let context = Arc::clone(context);
        engine.register_fn(
            name,
            move |window: &mut ScriptWindow,
                  change: ImmutableString|
                  -> Result<bool, Box<EvalAltResult>> {
                let change = SizeChange::from_str(change.as_str()).map_err(|error| {
                    Box::new(EvalAltResult::ErrorRuntime(error.into(), Position::NONE))
                })?;
                let action = if width {
                    Action::SetWindowWidthById {
                        id: window.id() as u64,
                        change,
                    }
                } else {
                    Action::SetWindowHeightById {
                        id: window.id() as u64,
                        change,
                    }
                };
                Ok(enqueue_action(&context, action))
            },
        );
    }

    let urgent_context = Arc::clone(context);
    engine.register_fn(
        "set_urgent",
        move |window: &mut ScriptWindow, urgent: bool| -> bool {
            let action = if urgent {
                Action::SetWindowUrgent(window.id() as u64)
            } else {
                Action::UnsetWindowUrgent(window.id() as u64)
            };
            enqueue_action(&urgent_context, action)
        },
    );

    let material_context = Arc::clone(context);
    engine.register_fn(
        "apply_material",
        move |window: &mut ScriptWindow, material: ImmutableString| -> bool {
            enqueue_actions(
                &material_context,
                vec![
                    Action::FocusWindow(window.id() as u64),
                    Action::SetMaterial(material.into_owned()),
                ],
            )
        },
    );

    let workspace_object_context = Arc::clone(context);
    engine.register_fn("focus", move |workspace: &mut ScriptWorkspace| -> bool {
        enqueue_action(
            &workspace_object_context,
            Action::FocusWorkspace(WorkspaceReference::Id(workspace.id() as u64)),
        )
    });

    let output_object_context = Arc::clone(context);
    engine.register_fn("focus", move |output: &mut ScriptOutput| -> bool {
        enqueue_action(
            &output_object_context,
            Action::FocusMonitor(output.name().into_owned()),
        )
    });

    for (name, value) in [("enable", true), ("disable", false)] {
        let context = Arc::clone(context);
        engine.register_fn(name, move |output: &mut ScriptOutput| -> bool {
            enqueue_output_change(
                &context,
                output.name().into_owned(),
                ScriptOutputChange::Enabled(value),
            )
        });
    }

    let scale_context = Arc::clone(context);
    engine.register_fn(
        "set_scale",
        move |output: &mut ScriptOutput, scale: rhai::FLOAT| -> bool {
            scale.is_finite()
                && scale > 0.0
                && enqueue_output_change(
                    &scale_context,
                    output.name().into_owned(),
                    ScriptOutputChange::Scale(scale),
                )
        },
    );

    let auto_scale_context = Arc::clone(context);
    engine.register_fn("set_auto_scale", move |output: &mut ScriptOutput| -> bool {
        enqueue_output_change(
            &auto_scale_context,
            output.name().into_owned(),
            ScriptOutputChange::AutoScale,
        )
    });

    let position_context = Arc::clone(context);
    engine.register_fn(
        "set_position",
        move |output: &mut ScriptOutput, x: INT, y: INT| -> bool {
            let (Ok(x), Ok(y)) = (i32::try_from(x), i32::try_from(y)) else {
                return false;
            };
            enqueue_output_change(
                &position_context,
                output.name().into_owned(),
                ScriptOutputChange::Position(x, y),
            )
        },
    );

    let auto_position_context = Arc::clone(context);
    engine.register_fn(
        "set_auto_position",
        move |output: &mut ScriptOutput| -> bool {
            enqueue_output_change(
                &auto_position_context,
                output.name().into_owned(),
                ScriptOutputChange::AutoPosition,
            )
        },
    );

    for with_refresh in [false, true] {
        let context = Arc::clone(context);
        if with_refresh {
            engine.register_fn(
                "set_mode",
                move |output: &mut ScriptOutput,
                      width: INT,
                      height: INT,
                      refresh: rhai::FLOAT|
                      -> bool {
                    let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height))
                    else {
                        return false;
                    };
                    refresh.is_finite()
                        && refresh > 0.0
                        && enqueue_output_change(
                            &context,
                            output.name().into_owned(),
                            ScriptOutputChange::Mode {
                                width,
                                height,
                                refresh: Some(refresh),
                            },
                        )
                },
            );
        } else {
            engine.register_fn(
                "set_mode",
                move |output: &mut ScriptOutput, width: INT, height: INT| -> bool {
                    let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height))
                    else {
                        return false;
                    };
                    enqueue_output_change(
                        &context,
                        output.name().into_owned(),
                        ScriptOutputChange::Mode {
                            width,
                            height,
                            refresh: None,
                        },
                    )
                },
            );
        }
    }

    let vrr_context = Arc::clone(context);
    engine.register_fn(
        "set_vrr",
        move |output: &mut ScriptOutput, enabled: bool, on_demand: bool| -> bool {
            enqueue_output_change(
                &vrr_context,
                output.name().into_owned(),
                ScriptOutputChange::Vrr { enabled, on_demand },
            )
        },
    );

    let transform_context = Arc::clone(context);
    engine.register_fn(
        "set_transform",
        move |output: &mut ScriptOutput, transform: ImmutableString| -> bool {
            enqueue_output_change(
                &transform_context,
                output.name().into_owned(),
                ScriptOutputChange::Transform(transform.into_owned()),
            )
        },
    );

    let max_bpc_context = Arc::clone(context);
    engine.register_fn(
        "set_max_bpc",
        move |output: &mut ScriptOutput, max_bpc: INT| -> bool {
            let Ok(max_bpc) = u8::try_from(max_bpc) else {
                return false;
            };
            matches!(max_bpc, 6 | 8 | 10 | 12 | 14 | 16)
                && enqueue_output_change(
                    &max_bpc_context,
                    output.name().into_owned(),
                    ScriptOutputChange::MaxBpc(max_bpc),
                )
        },
    );

    for (name, repeat) in [("set_timeout", false), ("set_interval", true)] {
        let context = Arc::clone(context);
        engine.register_fn(
            name,
            move |_: ScriptContext, timer_name: ImmutableString, delay_ms: INT| -> bool {
                let Ok(delay_ms) = u64::try_from(delay_ms) else {
                    return false;
                };
                enqueue_context_command(&context, |script| ScriptCommand::ScheduleTimer {
                    script,
                    name: timer_name.into_owned(),
                    delay: Duration::from_millis(delay_ms.max(1)),
                    repeat,
                })
            },
        );
    }

    let cancel_timer_context = Arc::clone(context);
    engine.register_fn(
        "cancel_timer",
        move |_: ScriptContext, timer_name: ImmutableString| -> bool {
            enqueue_context_command(&cancel_timer_context, |script| ScriptCommand::CancelTimer {
                script,
                name: timer_name.into_owned(),
            })
        },
    );

    let effect_number_context = Arc::clone(context);
    engine.register_fn(
        "set_effect",
        move |window: &mut ScriptWindow, parameter: ImmutableString, value: rhai::FLOAT| -> bool {
            value.is_finite()
                && enqueue_window_effect(
                    &effect_number_context,
                    window.id() as u64,
                    parameter.into_owned(),
                    ScriptEffectValue::Number(value),
                )
        },
    );
    let effect_int_context = Arc::clone(context);
    engine.register_fn(
        "set_effect",
        move |window: &mut ScriptWindow, parameter: ImmutableString, value: INT| -> bool {
            enqueue_window_effect(
                &effect_int_context,
                window.id() as u64,
                parameter.into_owned(),
                ScriptEffectValue::Number(value as f64),
            )
        },
    );
    let effect_bool_context = Arc::clone(context);
    engine.register_fn(
        "set_effect",
        move |window: &mut ScriptWindow, parameter: ImmutableString, value: bool| -> bool {
            enqueue_window_effect(
                &effect_bool_context,
                window.id() as u64,
                parameter.into_owned(),
                ScriptEffectValue::Bool(value),
            )
        },
    );

    let animate_effect_context = Arc::clone(context);
    engine.register_fn(
        "animate_effect",
        move |window: &mut ScriptWindow,
              parameter: ImmutableString,
              from: rhai::FLOAT,
              to: rhai::FLOAT,
              duration_ms: INT|
              -> bool {
            enqueue_window_effect_animation(
                &animate_effect_context,
                window.id() as u64,
                parameter.into_owned(),
                from,
                to,
                duration_ms,
                String::from("ease-in-out"),
            )
        },
    );
    let animate_effect_easing_context = Arc::clone(context);
    engine.register_fn(
        "animate_effect",
        move |window: &mut ScriptWindow,
              parameter: ImmutableString,
              from: rhai::FLOAT,
              to: rhai::FLOAT,
              duration_ms: INT,
              easing: ImmutableString|
              -> bool {
            enqueue_window_effect_animation(
                &animate_effect_easing_context,
                window.id() as u64,
                parameter.into_owned(),
                from,
                to,
                duration_ms,
                easing.into_owned(),
            )
        },
    );
}

fn enqueue_context_command(
    context: &Arc<Mutex<ApiContext>>,
    command: impl FnOnce(String) -> ScriptCommand,
) -> bool {
    let mut context = context.lock().unwrap();
    if !context.permissions.dispatch || context.commands.len() >= MAX_PENDING_COMMANDS {
        return false;
    }
    let script = context.script.clone();
    context.commands.push_back(command(script));
    true
}

fn enqueue_output_change(
    context: &Arc<Mutex<ApiContext>>,
    output: String,
    change: ScriptOutputChange,
) -> bool {
    enqueue_context_command(context, |script| ScriptCommand::Output {
        script,
        output,
        change,
    })
}

fn enqueue_window_effect(
    context: &Arc<Mutex<ApiContext>>,
    window_id: u64,
    parameter: String,
    value: ScriptEffectValue,
) -> bool {
    enqueue_context_command(context, |script| ScriptCommand::WindowEffect {
        script,
        window_id,
        parameter,
        value,
    })
}

fn enqueue_window_effect_animation(
    context: &Arc<Mutex<ApiContext>>,
    window_id: u64,
    parameter: String,
    from: f64,
    to: f64,
    duration_ms: INT,
    easing: String,
) -> bool {
    let Ok(duration_ms) = u64::try_from(duration_ms) else {
        return false;
    };
    if !from.is_finite()
        || !to.is_finite()
        || duration_ms == 0
        || !matches!(
            easing.as_str(),
            "linear" | "ease-in" | "ease-out" | "ease-in-out"
        )
    {
        return false;
    }
    enqueue_context_command(context, |script| ScriptCommand::AnimateWindowEffect {
        script,
        window_id,
        parameter,
        from,
        to,
        duration: Duration::from_millis(duration_ms),
        easing,
    })
}

fn targeted_column_actions(column: &ScriptColumn, action: Option<Action>) -> Vec<Action> {
    let mut actions = vec![
        Action::FocusWorkspace(WorkspaceReference::Id(column.workspace_id() as u64)),
        Action::FocusColumn(column.index() as usize),
    ];
    actions.extend(action);
    actions
}

fn register_column_actions(engine: &mut Engine, context: &Arc<Mutex<ApiContext>>) {
    let focus_context = Arc::clone(context);
    engine.register_fn("focus", move |column: &mut ScriptColumn| -> bool {
        enqueue_actions(&focus_context, targeted_column_actions(column, None))
    });

    let width_context = Arc::clone(context);
    engine.register_fn(
        "set_width",
        move |column: &mut ScriptColumn,
              change: ImmutableString|
              -> Result<bool, Box<EvalAltResult>> {
            let change = SizeChange::from_str(change.as_str()).map_err(|error| {
                Box::new(EvalAltResult::ErrorRuntime(error.into(), Position::NONE))
            })?;
            Ok(enqueue_actions(
                &width_context,
                targeted_column_actions(column, Some(Action::SetColumnWidth(change))),
            ))
        },
    );

    let display_context = Arc::clone(context);
    engine.register_fn(
        "set_display",
        move |column: &mut ScriptColumn,
              display: ImmutableString|
              -> Result<bool, Box<EvalAltResult>> {
            let display = match display.as_str() {
                "normal" => ColumnDisplay::Normal,
                "tabbed" => ColumnDisplay::Tabbed,
                value => {
                    return Err(eval_runtime_error(format!(
                        "unknown column display mode {value:?}"
                    )))
                }
            };
            Ok(enqueue_actions(
                &display_context,
                targeted_column_actions(column, Some(Action::SetColumnDisplay(display))),
            ))
        },
    );

    for (name, action) in [
        ("center", Action::CenterColumn),
        ("toggle_tabbed", Action::ToggleColumnTabbedDisplay),
        ("expand", Action::ExpandColumnToAvailableWidth),
        ("move_left", Action::MoveColumnLeft),
        ("move_right", Action::MoveColumnRight),
        ("move_to_first", Action::MoveColumnToFirst),
        ("move_to_last", Action::MoveColumnToLast),
    ] {
        let context = Arc::clone(context);
        engine.register_fn(name, move |column: &mut ScriptColumn| -> bool {
            enqueue_actions(
                &context,
                targeted_column_actions(column, Some(action.clone())),
            )
        });
    }

    let move_index_context = Arc::clone(context);
    engine.register_fn(
        "move_to_index",
        move |column: &mut ScriptColumn, index: INT| -> bool {
            let Ok(index) = usize::try_from(index) else {
                return false;
            };
            enqueue_actions(
                &move_index_context,
                targeted_column_actions(column, Some(Action::MoveColumnToIndex(index))),
            )
        },
    );

    let move_workspace_context = Arc::clone(context);
    engine.register_fn(
        "move_to_workspace",
        move |column: &mut ScriptColumn, workspace: ImmutableString| -> bool {
            enqueue_actions(
                &move_workspace_context,
                targeted_column_actions(
                    column,
                    Some(Action::MoveColumnToWorkspace(
                        WorkspaceReference::Name(workspace.into_owned()),
                        false,
                    )),
                ),
            )
        },
    );

    let move_output_context = Arc::clone(context);
    engine.register_fn(
        "move_to_output",
        move |column: &mut ScriptColumn, output: ImmutableString| -> bool {
            enqueue_actions(
                &move_output_context,
                targeted_column_actions(
                    column,
                    Some(Action::MoveColumnToMonitor(output.into_owned())),
                ),
            )
        },
    );

    let workspace_output_context = Arc::clone(context);
    engine.register_fn(
        "move_to_output",
        move |workspace: &mut ScriptWorkspace, output: ImmutableString| -> bool {
            enqueue_action(
                &workspace_output_context,
                Action::MoveWorkspaceToMonitorByRef {
                    output_name: output.into_owned(),
                    reference: WorkspaceReference::Id(workspace.id() as u64),
                },
            )
        },
    );

    let workspace_index_context = Arc::clone(context);
    engine.register_fn(
        "move_to_index",
        move |workspace: &mut ScriptWorkspace, index: INT| -> bool {
            let Ok(index) = usize::try_from(index) else {
                return false;
            };
            enqueue_action(
                &workspace_index_context,
                Action::MoveWorkspaceToIndexByRef {
                    new_idx: index,
                    reference: WorkspaceReference::Id(workspace.id() as u64),
                },
            )
        },
    );

    let workspace_name_context = Arc::clone(context);
    engine.register_fn(
        "set_name",
        move |workspace: &mut ScriptWorkspace, name: ImmutableString| -> bool {
            enqueue_action(
                &workspace_name_context,
                Action::SetWorkspaceNameByRef {
                    name: name.into_owned(),
                    reference: WorkspaceReference::Id(workspace.id() as u64),
                },
            )
        },
    );

    let workspace_center_context = Arc::clone(context);
    engine.register_fn(
        "center_columns",
        move |workspace: &mut ScriptWorkspace| -> bool {
            enqueue_actions(
                &workspace_center_context,
                vec![
                    Action::FocusWorkspace(WorkspaceReference::Id(workspace.id() as u64)),
                    Action::CenterVisibleColumns,
                ],
            )
        },
    );
}

fn register_compositor_actions(engine: &mut Engine, context: &Arc<Mutex<ApiContext>>) {
    let batch_context = Arc::clone(context);
    engine.register_fn(
        "batch",
        move |_: ScriptContext, sources: Array| -> Result<bool, Box<EvalAltResult>> {
            let mut actions = Vec::with_capacity(sources.len());
            for source in sources {
                let Some(source) = source.try_cast::<ImmutableString>() else {
                    return Err(eval_runtime_error(
                        "batch entries must be action strings".into(),
                    ));
                };
                let action = niri_config::parse_action(source.as_str()).map_err(|error| {
                    eval_runtime_error(format!("invalid batch action {source:?}: {error}"))
                })?;
                actions.push(action);
            }
            Ok(enqueue_actions(&batch_context, actions))
        },
    );

    let spawn_context = Arc::clone(context);
    engine.register_fn(
        "launch",
        move |_: ScriptContext, command: Array| -> Result<bool, Box<EvalAltResult>> {
            let command = command
                .into_iter()
                .map(|argument| {
                    argument
                        .try_cast::<ImmutableString>()
                        .map(ImmutableString::into_owned)
                        .ok_or_else(|| {
                            eval_runtime_error("launch arguments must be strings".into())
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(enqueue_spawn_action(&spawn_context, Action::Spawn(command)))
        },
    );

    let spawn_sh_context = Arc::clone(context);
    engine.register_fn(
        "launch_sh",
        move |_: ScriptContext, command: ImmutableString| -> bool {
            enqueue_spawn_action(&spawn_sh_context, Action::SpawnSh(command.into_owned()))
        },
    );

    let workspace_context = Arc::clone(context);
    engine.register_fn(
        "focus_workspace",
        move |_: ScriptContext, workspace: ImmutableString| -> bool {
            enqueue_action(
                &workspace_context,
                Action::FocusWorkspace(WorkspaceReference::Name(workspace.into_owned())),
            )
        },
    );

    let output_context = Arc::clone(context);
    engine.register_fn(
        "focus_output",
        move |_: ScriptContext, output: ImmutableString| -> bool {
            enqueue_action(&output_context, Action::FocusMonitor(output.into_owned()))
        },
    );

    let profile_context = Arc::clone(context);
    engine.register_fn(
        "set_animation_profile",
        move |_: ScriptContext, profile: ImmutableString| -> bool {
            enqueue_action(
                &profile_context,
                Action::SetAnimationProfile(profile.into_owned()),
            )
        },
    );

    let material_context = Arc::clone(context);
    engine.register_fn(
        "set_material",
        move |_: ScriptContext, material: ImmutableString| -> bool {
            enqueue_action(
                &material_context,
                Action::SetMaterial(material.into_owned()),
            )
        },
    );

    let scratch_context = Arc::clone(context);
    engine.register_fn(
        "toggle_special_workspace",
        move |_: ScriptContext, name: ImmutableString| -> bool {
            enqueue_action(
                &scratch_context,
                Action::ToggleScratchColumn(name.into_owned()),
            )
        },
    );

    let overview_context = Arc::clone(context);
    engine.register_fn("toggle_overview", move |_: ScriptContext| -> bool {
        enqueue_action(&overview_context, Action::ToggleOverview)
    });

    let get_context = Arc::clone(context);
    engine.register_fn(
        "get",
        move |_: ScriptContext, key: ImmutableString| -> Dynamic {
            let context = get_context.lock().unwrap();
            if !context.permissions.read_state {
                return Dynamic::UNIT;
            }
            context
                .storage
                .get(&context.script)
                .and_then(|storage| storage.get(key.as_str()))
                .cloned()
                .unwrap_or(Dynamic::UNIT)
        },
    );

    let get_default_context = Arc::clone(context);
    engine.register_fn(
        "get",
        move |_: ScriptContext, key: ImmutableString, default: Dynamic| -> Dynamic {
            let context = get_default_context.lock().unwrap();
            if !context.permissions.read_state {
                return default;
            }
            context
                .storage
                .get(&context.script)
                .and_then(|storage| storage.get(key.as_str()))
                .cloned()
                .unwrap_or(default)
        },
    );

    let set_context = Arc::clone(context);
    engine.register_fn(
        "set",
        move |_: ScriptContext, key: ImmutableString, value: Dynamic| -> bool {
            let mut context = set_context.lock().unwrap();
            if context.script.is_empty() {
                return false;
            }
            let script = context.script.clone();
            let storage = context.storage.entry(script).or_default();
            if !storage.contains_key(key.as_str()) && storage.len() >= MAX_STORAGE_KEYS {
                return false;
            }
            storage.insert(key.into(), value);
            true
        },
    );

    let remove_context = Arc::clone(context);
    engine.register_fn(
        "remove",
        move |_: ScriptContext, key: ImmutableString| -> bool {
            let mut context = remove_context.lock().unwrap();
            let script = context.script.clone();
            context
                .storage
                .get_mut(&script)
                .and_then(|storage| storage.remove(key.as_str()))
                .is_some()
        },
    );
}

fn enqueue_spawn_action(context: &Arc<Mutex<ApiContext>>, action: Action) -> bool {
    let mut context = context.lock().unwrap();
    if !context.permissions.dispatch
        || !context.permissions.spawn
        || context.commands.len() >= MAX_PENDING_COMMANDS
    {
        return false;
    }
    let script = context.script.clone();
    context
        .commands
        .push_back(ScriptCommand::Action { script, action });
    true
}

fn snapshot_maps(context: &Arc<Mutex<ApiContext>>, key: &str) -> Vec<Map> {
    let context = context.lock().unwrap();
    if !context.permissions.read_state {
        return Vec::new();
    }
    context
        .state
        .get(key)
        .cloned()
        .and_then(Dynamic::try_cast::<Array>)
        .unwrap_or_default()
        .into_iter()
        .filter_map(Dynamic::try_cast::<Map>)
        .collect()
}

fn map_int(map: &Map, key: &str) -> INT {
    map.get(key)
        .and_then(|value| value.clone().try_cast::<INT>())
        .unwrap_or_default()
}

fn map_float(map: &Map, key: &str) -> rhai::FLOAT {
    map.get(key)
        .and_then(|value| value.clone().try_cast::<rhai::FLOAT>())
        .unwrap_or_default()
}

fn map_bool(map: &Map, key: &str) -> bool {
    map.get(key)
        .and_then(|value| value.clone().try_cast::<bool>())
        .unwrap_or_default()
}

fn map_string(map: &Map, key: &str) -> ImmutableString {
    map.get(key)
        .and_then(|value| value.clone().try_cast::<ImmutableString>())
        .unwrap_or_default()
}

impl ScriptWindow {
    fn id(&self) -> INT {
        map_int(&self.data, "id")
    }
    fn title(&self) -> ImmutableString {
        map_string(&self.data, "title")
    }
    fn app_id(&self) -> ImmutableString {
        map_string(&self.data, "app_id")
    }
    fn pid(&self) -> INT {
        map_int(&self.data, "pid")
    }
    fn workspace_id(&self) -> INT {
        map_int(&self.data, "workspace_id")
    }
    fn output(&self) -> ImmutableString {
        map_string(&self.data, "output")
    }
    fn focused(&self) -> bool {
        map_bool(&self.data, "focused")
    }
    fn floating(&self) -> bool {
        map_bool(&self.data, "floating")
    }
    fn urgent(&self) -> bool {
        map_bool(&self.data, "urgent")
    }
    fn fullscreen(&self) -> bool {
        map_bool(&self.data, "fullscreen")
    }
    fn width(&self) -> INT {
        map_int(&self.data, "width")
    }
    fn height(&self) -> INT {
        map_int(&self.data, "height")
    }
    fn column_index(&self) -> INT {
        map_int(&self.data, "column_index")
    }
    fn tile_index(&self) -> INT {
        map_int(&self.data, "tile_index")
    }
}

impl ScriptWorkspace {
    fn id(&self) -> INT {
        map_int(&self.data, "id")
    }
    fn index(&self) -> INT {
        map_int(&self.data, "index")
    }
    fn name(&self) -> ImmutableString {
        map_string(&self.data, "name")
    }
    fn output(&self) -> ImmutableString {
        map_string(&self.data, "output")
    }
    fn active(&self) -> bool {
        map_bool(&self.data, "active")
    }
    fn focused(&self) -> bool {
        map_bool(&self.data, "focused")
    }
    fn urgent(&self) -> bool {
        map_bool(&self.data, "urgent")
    }
    fn window_ids(&self) -> Array {
        self.data
            .get("window_ids")
            .cloned()
            .and_then(Dynamic::try_cast::<Array>)
            .unwrap_or_default()
    }
}

impl ScriptColumn {
    fn id(&self) -> ImmutableString {
        map_string(&self.data, "id")
    }
    fn workspace_id(&self) -> INT {
        map_int(&self.data, "workspace_id")
    }
    fn index(&self) -> INT {
        map_int(&self.data, "index")
    }
    fn output(&self) -> ImmutableString {
        map_string(&self.data, "output")
    }
    fn width(&self) -> rhai::FLOAT {
        map_float(&self.data, "width")
    }
    fn focused(&self) -> bool {
        map_bool(&self.data, "focused")
    }
    fn window_ids(&self) -> Array {
        self.data
            .get("window_ids")
            .cloned()
            .and_then(Dynamic::try_cast::<Array>)
            .unwrap_or_default()
    }
}

impl ScriptOutput {
    fn name(&self) -> ImmutableString {
        map_string(&self.data, "name")
    }
    fn width(&self) -> INT {
        map_int(&self.data, "width")
    }
    fn height(&self) -> INT {
        map_int(&self.data, "height")
    }
    fn scale(&self) -> rhai::FLOAT {
        map_float(&self.data, "scale")
    }
    fn focused(&self) -> bool {
        map_bool(&self.data, "focused")
    }
    fn workspace(&self) -> ImmutableString {
        map_string(&self.data, "workspace")
    }
}

// ── Script KDL config ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn engine_with_script(source: &str) -> ScriptEngine {
        let mut engine = ScriptEngine::new(true, None);
        let ast = engine.rhai_engine.compile(source).unwrap();
        engine.scripts.push(LoadedScript {
            name: String::from("test"),
            ast,
            events: vec![String::from("*")],
            permissions: ScriptPermissions::default(),
        });
        engine
    }

    fn state() -> Map {
        let mut state = Map::new();
        state.insert("workspace".into(), "dev".into());
        state
    }

    fn detailed_state() -> Map {
        let mut window = Map::new();
        window.insert("id".into(), 42_i64.into());
        window.insert("app_id".into(), "firefox".into());
        window.insert("title".into(), "Picture-in-Picture".into());
        window.insert("workspace_id".into(), 7_i64.into());
        window.insert("output".into(), "eDP-1".into());
        window.insert("focused".into(), true.into());
        window.insert("floating".into(), false.into());
        window.insert("width".into(), 800_i64.into());
        window.insert("height".into(), 600_i64.into());
        window.insert("column_index".into(), 2_i64.into());
        window.insert("tile_index".into(), 1_i64.into());

        let mut state = state();
        state.insert("windows".into(), vec![Dynamic::from(window)].into());

        let mut workspace = Map::new();
        workspace.insert("id".into(), 7_i64.into());
        workspace.insert("name".into(), "dev".into());
        workspace.insert("index".into(), 1_i64.into());
        workspace.insert("output".into(), "eDP-1".into());
        let mut output = Map::new();
        output.insert("name".into(), "eDP-1".into());
        output.insert("width".into(), 1920_i64.into());
        output.insert("height".into(), 1080_i64.into());
        output.insert("scale".into(), 1.0_f64.into());

        state.insert("workspaces".into(), vec![Dynamic::from(workspace)].into());
        state.insert("outputs".into(), vec![Dynamic::from(output)].into());

        let mut column = Map::new();
        column.insert("id".into(), "7:2".into());
        column.insert("workspace_id".into(), 7_i64.into());
        column.insert("index".into(), 2_i64.into());
        column.insert("output".into(), "eDP-1".into());
        column.insert("width".into(), 800.0_f64.into());
        column.insert("focused".into(), true.into());
        column.insert("window_ids".into(), vec![Dynamic::from(42_i64)].into());
        state.insert("columns".into(), vec![Dynamic::from(column)].into());
        state.insert(
            "materials".into(),
            vec![Dynamic::from("glass"), Dynamic::from("paper")].into(),
        );
        state.insert(
            "animation_profiles".into(),
            vec![Dynamic::from("fast")].into(),
        );
        state.insert(
            "rule_trace".into(),
            vec![Dynamic::from("[match] browser")].into(),
        );
        state
    }

    #[test]
    fn callback_can_dispatch_show_hud_and_read_state() {
        let engine = engine_with_script(
            r#"
                fn on_event(event, state) {
                    hud(state.workspace);
                    dispatch("toggle-overview");
                }
            "#,
        );

        engine.dispatch_event(&LiquidEvent::ConfigReloaded, &state());
        let commands = engine.take_commands();
        assert_eq!(
            commands,
            vec![
                ScriptCommand::Hud {
                    script: String::from("test"),
                    message: String::from("dev"),
                },
                ScriptCommand::Dispatch {
                    script: String::from("test"),
                    action: String::from("toggle-overview"),
                    allow_spawn: false,
                },
            ],
            "{:?}",
            engine.errors()
        );
    }

    #[test]
    fn one_argument_callback_can_call_get_state() {
        let engine = engine_with_script(
            r#"
                fn on_event(event) {
                    hud(get_state().workspace);
                }
            "#,
        );

        engine.dispatch_event(&LiquidEvent::ConfigReloaded, &state());
        let commands = engine.take_commands();
        assert_eq!(
            commands,
            vec![ScriptCommand::Hud {
                script: String::from("test"),
                message: String::from("dev"),
            }],
            "{:?}",
            engine.errors()
        );
    }

    #[test]
    fn top_level_event_scripts_remain_supported() {
        let engine = engine_with_script(
            r#"
                if event.kind == "SafeModeToggled" {
                    hud("safe-mode-event");
                }
            "#,
        );

        engine.dispatch_event(&LiquidEvent::SafeModeToggled { active: false }, &state());
        assert!(matches!(
            engine.take_commands().as_slice(),
            [ScriptCommand::Hud { message, .. }] if message == "safe-mode-event"
        ));
    }

    #[test]
    fn failed_script_rolls_back_queued_commands() {
        let engine = engine_with_script(
            r#"
                hud("must-not-run");
                throw "failure";
            "#,
        );

        engine.dispatch_event(&LiquidEvent::ConfigReloaded, &state());
        assert!(engine.take_commands().is_empty());
        assert!(engine
            .errors()
            .iter()
            .any(|error| error.contains("failure")));
    }

    #[test]
    fn named_window_hook_uses_typed_snapshot_and_actions() {
        let engine = engine_with_script(
            r#"
                fn on_window_open(event, state, ctx) {
                    let window = ctx.window(event.id);
                    if window.app_id == "firefox" && window.width == 800 {
                        window.set_floating(true);
                        window.set_width("50%");
                        ctx.focus_workspace("web");
                    }
                }
            "#,
        );

        engine.dispatch_event(
            &LiquidEvent::WindowOpened {
                id: 42,
                app_id: Some(String::from("firefox")),
                title: Some(String::from("Picture-in-Picture")),
            },
            &detailed_state(),
        );

        assert_eq!(
            engine.take_commands(),
            vec![
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::MoveWindowToFloatingById(42),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::SetWindowWidthById {
                        id: 42,
                        change: SizeChange::SetProportion(50.0),
                    },
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::FocusWorkspace(WorkspaceReference::Name(String::from("web"))),
                },
            ],
            "{:?}",
            engine.errors()
        );
    }

    #[test]
    fn workspace_and_output_snapshots_are_actionable() {
        let engine = engine_with_script(
            r#"
                fn on_config_reloaded(event, ctx) {
                    let workspace = ctx.workspace("dev");
                    let output = ctx.output("eDP-1");
                    if workspace.output == output.name && output.width == 1920 {
                        workspace.focus();
                        output.focus();
                    }
                }
            "#,
        );

        engine.dispatch_event(&LiquidEvent::ConfigReloaded, &detailed_state());
        assert_eq!(
            engine.take_commands(),
            vec![
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::FocusWorkspace(WorkspaceReference::Id(7)),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::FocusMonitor(String::from("eDP-1")),
                },
            ]
        );
    }

    #[test]
    fn columns_expose_niri_shaped_state_and_actions() {
        let engine = engine_with_script(
            r#"
                fn on_config_reloaded(event, ctx) {
                    let column = ctx.focused_column();
                    if column.id == "7:2" && column.width == 800.0 && column.window_ids[0] == 42 {
                        column.set_width("60%");
                        column.set_display("tabbed");
                    }
                    let workspace = ctx.workspace(7);
                    workspace.center_columns();
                    workspace.move_to_output("DP-1");
                }
            "#,
        );
        engine.dispatch_event(&LiquidEvent::ConfigReloaded, &detailed_state());
        assert_eq!(
            engine.take_commands(),
            vec![
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::FocusWorkspace(WorkspaceReference::Id(7)),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::FocusColumn(2),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::SetColumnWidth(SizeChange::SetProportion(60.0)),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::FocusWorkspace(WorkspaceReference::Id(7)),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::FocusColumn(2),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::SetColumnDisplay(ColumnDisplay::Tabbed),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::FocusWorkspace(WorkspaceReference::Id(7)),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::CenterVisibleColumns,
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::MoveWorkspaceToMonitorByRef {
                        output_name: String::from("DP-1"),
                        reference: WorkspaceReference::Id(7),
                    },
                },
            ]
        );
    }

    #[test]
    fn batch_validates_every_action_before_queueing() {
        let valid = engine_with_script(
            r#"
                fn on_config_reloaded(event, ctx) {
                    ctx.batch(["focus-column 2", "set-column-width \"50%\"", "center-column"]);
                }
            "#,
        );
        valid.dispatch_event(&LiquidEvent::ConfigReloaded, &detailed_state());
        assert_eq!(
            valid.take_commands(),
            vec![
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::FocusColumn(2),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::SetColumnWidth(SizeChange::SetProportion(50.0)),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::CenterColumn,
                },
            ]
        );

        let invalid = engine_with_script(
            r#"
                fn on_config_reloaded(event, ctx) {
                    ctx.batch(["center-column", "not-an-action"]);
                }
            "#,
        );
        invalid.dispatch_event(&LiquidEvent::ConfigReloaded, &detailed_state());
        assert!(invalid.take_commands().is_empty());
        assert!(invalid
            .errors()
            .iter()
            .any(|error| error.contains("invalid batch action")));
    }

    #[test]
    fn action_events_expose_structured_arguments() {
        let event = action_event(&Action::MoveWindowToWorkspaceById {
            window_id: 42,
            reference: WorkspaceReference::Name(String::from("web")),
            focus: false,
        });
        assert_eq!(map_string(&event, "kind"), "MoveWindowToWorkspaceById");
        let args = event
            .get("args")
            .cloned()
            .and_then(Dynamic::try_cast::<Map>)
            .unwrap();
        assert_eq!(map_int(&args, "window_id"), 42);
        assert!(!map_bool(&args, "focus"));
        let workspace = args
            .get("workspace")
            .cloned()
            .and_then(Dynamic::try_cast::<Map>)
            .unwrap();
        assert_eq!(map_string(&workspace, "type"), "name");
        assert_eq!(map_string(&workspace, "value"), "web");

        let event = action_event(&Action::MoveWorkspaceToMonitorByRef {
            output_name: String::from("DP-1"),
            reference: WorkspaceReference::Id(7),
        });
        let args = event
            .get("args")
            .cloned()
            .and_then(Dynamic::try_cast::<Map>)
            .unwrap();
        assert_eq!(map_string(&args, "output"), "DP-1");
        let workspace = args
            .get("workspace")
            .cloned()
            .and_then(Dynamic::try_cast::<Map>)
            .unwrap();
        assert_eq!(map_string(&workspace, "type"), "id");
        assert_eq!(map_int(&workspace, "value"), 7);
    }

    #[test]
    fn scripts_can_inspect_profiles_rules_and_emit_trace() {
        let engine = engine_with_script(
            r#"
                fn on_config_reloaded(event, ctx) {
                    ctx.trace(`${ctx.materials()[0]}:${ctx.animation_profiles()[0]}:${ctx.rule_trace()[0]}`);
                }
            "#,
        );
        engine.dispatch_event(&LiquidEvent::ConfigReloaded, &detailed_state());
        assert_eq!(
            engine.traces(),
            vec![String::from("test: glass:fast:[match] browser")]
        );
    }

    #[test]
    fn key_and_gesture_policies_can_consume_and_replace_input() {
        let engine = engine_with_script(
            r#"
                fn on_key(event, state, ctx) {
                    if event.pressed && event.ctrl && event.key == "space" {
                        return "toggle-overview";
                    }
                    false
                }

                fn on_gesture(event, ctx) {
                    if event.gesture == "swipe" && event.phase == "begin" && event.fingers == 4 {
                        return #{ consume: true, action: "focus-workspace \"web\"" };
                    }
                    false
                }
            "#,
        );

        let mut key = Map::new();
        key.insert("pressed".into(), true.into());
        key.insert("ctrl".into(), true.into());
        key.insert("key".into(), "space".into());
        assert!(engine.dispatch_input_policy("on_key", key, &detailed_state()));

        let mut gesture = Map::new();
        gesture.insert("gesture".into(), "swipe".into());
        gesture.insert("phase".into(), "begin".into());
        gesture.insert("fingers".into(), 4_i64.into());
        assert!(engine.dispatch_input_policy("on_gesture", gesture, &detailed_state()));

        assert_eq!(
            engine.take_commands(),
            vec![
                ScriptCommand::Dispatch {
                    script: String::from("test"),
                    action: String::from("toggle-overview"),
                    allow_spawn: false,
                },
                ScriptCommand::Dispatch {
                    script: String::from("test"),
                    action: String::from("focus-workspace \"web\""),
                    allow_spawn: false,
                },
            ]
        );
    }

    #[test]
    fn action_policy_can_cancel_or_replace_any_action() {
        let engine = engine_with_script(
            r#"
                fn before_action(event, state, ctx) {
                    if event.kind == "Quit" {
                        return true;
                    }
                    if event.kind == "CloseWindow" {
                        return "toggle-overview";
                    }
                    false
                }
            "#,
        );

        let mut quit = Map::new();
        quit.insert("kind".into(), "Quit".into());
        assert!(engine.dispatch_input_policy("before_action", quit, &detailed_state()));

        let mut close = Map::new();
        close.insert("kind".into(), "CloseWindow".into());
        assert!(engine.dispatch_input_policy("before_action", close, &detailed_state()));
        assert_eq!(
            engine.take_commands(),
            vec![ScriptCommand::Dispatch {
                script: String::from("test"),
                action: String::from("toggle-overview"),
                allow_spawn: false,
            }]
        );
    }

    #[test]
    fn process_launching_requires_explicit_permission() {
        let source = r#"
            fn on_config_reloaded(event, ctx) {
                ctx.launch(["foot", "--title", "script"]);
                ctx.launch_sh("notify-send ready");
            }
        "#;
        let denied = engine_with_script(source);
        denied.dispatch_event(&LiquidEvent::ConfigReloaded, &detailed_state());
        assert!(denied.take_commands().is_empty());

        let mut allowed = engine_with_script(source);
        allowed.scripts[0].permissions.spawn = true;
        allowed.dispatch_event(&LiquidEvent::ConfigReloaded, &detailed_state());
        assert_eq!(
            allowed.take_commands(),
            vec![
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::Spawn(vec![
                        String::from("foot"),
                        String::from("--title"),
                        String::from("script"),
                    ]),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::SpawnSh(String::from("notify-send ready")),
                },
            ]
        );
    }

    #[test]
    fn before_window_map_merges_typed_placement_policy() {
        let engine = engine_with_script(
            r#"
                fn before_window_map(window, state, ctx) {
                    if window.app_id == "firefox" {
                        return #{
                            floating: true,
                            focus: false,
                            workspace: "web",
                            output: "DP-1",
                            width: "55%",
                            height: 700,
                            full_width: true,
                        };
                    }
                }
            "#,
        );
        let mut window = Map::new();
        window.insert("app_id".into(), "firefox".into());

        let policy = engine.before_window_map(window, &detailed_state());
        assert!(policy.accept);
        assert_eq!(policy.floating, Some(true));
        assert_eq!(policy.focus, Some(false));
        assert_eq!(policy.workspace.as_deref(), Some("web"));
        assert_eq!(policy.output.as_deref(), Some("DP-1"));
        assert_eq!(policy.width, Some(PresetSize::Proportion(0.55)));
        assert_eq!(policy.height, Some(PresetSize::Fixed(700)));
        assert_eq!(policy.full_width, Some(true));
    }

    #[test]
    fn runtime_scripts_can_import_sibling_modules() {
        let shell = xshell::Shell::new().unwrap();
        let directory = shell.create_temp_dir().unwrap();
        std::fs::write(
            directory.path().join("helpers.rhai"),
            "export const MESSAGE = \"from-module\";",
        )
        .unwrap();
        std::fs::write(
            directory.path().join("main.rhai"),
            r#"
                fn on_config_reloaded(event, ctx) {
                    import "helpers" as helpers;
                    hud(helpers::MESSAGE);
                }
            "#,
        )
        .unwrap();

        let mut engine = ScriptEngine::new(true, Some(directory.path().to_owned()));
        engine.load_scripts();
        engine.dispatch_event(&LiquidEvent::ConfigReloaded, &detailed_state());
        assert!(matches!(
            engine.take_commands().as_slice(),
            [ScriptCommand::Hud { message, .. }] if message == "from-module"
        ));
    }

    #[test]
    fn reload_on_change_detects_new_script_or_module_files() {
        let shell = xshell::Shell::new().unwrap();
        let directory = shell.create_temp_dir().unwrap();
        std::fs::write(directory.path().join("main.rhai"), "fn on_event(event) {}").unwrap();
        let mut engine = ScriptEngine::new(true, Some(directory.path().to_owned()));
        engine.load_scripts();
        engine.set_reload_on_change(true);

        std::fs::write(
            directory.path().join("new-module.rhai"),
            "export const X = 1;",
        )
        .unwrap();
        engine.next_watch_check = Instant::now();
        assert!(engine.poll_reload_on_change());
        assert_eq!(engine.list_scripts().len(), 2);

        std::fs::write(directory.path().join("broken.rhai"), "fn {").unwrap();
        engine.next_watch_check = Instant::now();
        assert!(!engine.poll_reload_on_change());
        assert_eq!(engine.list_scripts().len(), 2);
        assert!(!engine.errors().is_empty());
    }

    #[test]
    fn timers_outputs_and_effects_are_typed_commands() {
        let engine = engine_with_script(
            r#"
                fn on_config_reloaded(event, ctx) {
                    ctx.set_timeout("once", 25);
                    ctx.set_interval("pulse", 1000);
                    let output = ctx.output("eDP-1");
                    output.set_scale(1.25);
                    output.set_position(100, 200);
                    output.set_vrr(true, true);
                    output.set_transform("90");
                    let window = ctx.window(42);
                    window.set_effect("bloom", 0.8);
                    window.set_effect("blur", true);
                }
            "#,
        );

        engine.dispatch_event(&LiquidEvent::ConfigReloaded, &detailed_state());
        assert_eq!(
            engine.take_commands(),
            vec![
                ScriptCommand::ScheduleTimer {
                    script: String::from("test"),
                    name: String::from("once"),
                    delay: Duration::from_millis(25),
                    repeat: false,
                },
                ScriptCommand::ScheduleTimer {
                    script: String::from("test"),
                    name: String::from("pulse"),
                    delay: Duration::from_millis(1000),
                    repeat: true,
                },
                ScriptCommand::Output {
                    script: String::from("test"),
                    output: String::from("eDP-1"),
                    change: ScriptOutputChange::Scale(1.25),
                },
                ScriptCommand::Output {
                    script: String::from("test"),
                    output: String::from("eDP-1"),
                    change: ScriptOutputChange::Position(100, 200),
                },
                ScriptCommand::Output {
                    script: String::from("test"),
                    output: String::from("eDP-1"),
                    change: ScriptOutputChange::Vrr {
                        enabled: true,
                        on_demand: true,
                    },
                },
                ScriptCommand::Output {
                    script: String::from("test"),
                    output: String::from("eDP-1"),
                    change: ScriptOutputChange::Transform(String::from("90")),
                },
                ScriptCommand::WindowEffect {
                    script: String::from("test"),
                    window_id: 42,
                    parameter: String::from("bloom"),
                    value: ScriptEffectValue::Number(0.8),
                },
                ScriptCommand::WindowEffect {
                    script: String::from("test"),
                    window_id: 42,
                    parameter: String::from("blur"),
                    value: ScriptEffectValue::Bool(true),
                },
            ]
        );
    }

    #[test]
    fn effect_animation_is_queued_for_native_interpolation() {
        let engine = engine_with_script(
            r#"
                fn on_config_reloaded(event, ctx) {
                    ctx.window(42).animate_effect("bloom", 0.0, 0.8, 250, "ease-out");
                }
            "#,
        );
        engine.dispatch_event(&LiquidEvent::ConfigReloaded, &detailed_state());
        assert_eq!(
            engine.take_commands(),
            vec![ScriptCommand::AnimateWindowEffect {
                script: String::from("test"),
                window_id: 42,
                parameter: String::from("bloom"),
                from: 0.0,
                to: 0.8,
                duration: Duration::from_millis(250),
                easing: String::from("ease-out"),
            }]
        );
    }

    #[test]
    fn timer_events_fire_once_or_repeat() {
        let engine = ScriptEngine::new(true, None);
        engine.schedule_timer(
            String::from("test"),
            String::from("once"),
            Duration::ZERO,
            false,
        );
        let events = engine.take_due_timer_events();
        assert_eq!(
            events,
            vec![LiquidEvent::Timer {
                script: String::from("test"),
                name: String::from("once"),
            }]
        );
        assert!(engine.take_due_timer_events().is_empty());
    }

    #[test]
    fn script_storage_persists_between_callbacks() {
        let engine = engine_with_script(
            r#"
                fn on_config_reloaded(event, ctx) {
                    let count = ctx.get("count", 0) + 1;
                    ctx.set("count", count);
                    hud(`${count}`);
                }
            "#,
        );
        engine.dispatch_event(&LiquidEvent::ConfigReloaded, &detailed_state());
        engine.dispatch_event(&LiquidEvent::ConfigReloaded, &detailed_state());
        assert_eq!(
            engine.take_commands(),
            vec![
                ScriptCommand::Hud {
                    script: String::from("test"),
                    message: String::from("1"),
                },
                ScriptCommand::Hud {
                    script: String::from("test"),
                    message: String::from("2"),
                },
            ]
        );
    }

    #[test]
    fn typed_action_error_rolls_back_prior_commands() {
        let engine = engine_with_script(
            r#"
                fn on_window_open(event, state, ctx) {
                    let window = ctx.window(event.id);
                    window.focus();
                    window.set_width("not-a-size");
                }
            "#,
        );

        engine.dispatch_event(
            &LiquidEvent::WindowOpened {
                id: 42,
                app_id: None,
                title: None,
            },
            &detailed_state(),
        );

        assert!(engine.take_commands().is_empty());
        assert!(engine
            .errors()
            .iter()
            .any(|error| error.contains("error parsing value")));
    }

    #[test]
    fn window_hook_return_value_applies_policy() {
        let engine = engine_with_script(
            r#"
                fn on_window_open(event, state, ctx) {
                    #{
                        focus: true,
                        floating: true,
                        workspace: "chat",
                        width: "70%",
                    }
                }
            "#,
        );

        engine.dispatch_event(
            &LiquidEvent::WindowOpened {
                id: 42,
                app_id: None,
                title: None,
            },
            &detailed_state(),
        );

        assert_eq!(
            engine.take_commands(),
            vec![
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::FocusWindow(42),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::MoveWindowToFloatingById(42),
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::MoveWindowToWorkspaceById {
                        window_id: 42,
                        reference: WorkspaceReference::Name(String::from("chat")),
                        focus: false,
                    },
                },
                ScriptCommand::Action {
                    script: String::from("test"),
                    action: Action::SetWindowWidthById {
                        id: 42,
                        change: SizeChange::SetProportion(70.0),
                    },
                },
            ]
        );
    }

    #[test]
    fn false_window_hook_result_closes_window() {
        let engine = engine_with_script("fn on_window_open(event) { false }");
        engine.dispatch_event(
            &LiquidEvent::WindowOpened {
                id: 42,
                app_id: None,
                title: None,
            },
            &detailed_state(),
        );
        assert_eq!(
            engine.take_commands(),
            vec![ScriptCommand::Action {
                script: String::from("test"),
                action: Action::CloseWindowById(42),
            }]
        );
    }

    #[test]
    fn generic_callback_return_value_is_not_a_window_policy() {
        let engine = engine_with_script("fn on_event(event) { false }");
        engine.dispatch_event(
            &LiquidEvent::WindowOpened {
                id: 42,
                app_id: None,
                title: None,
            },
            &detailed_state(),
        );
        assert!(engine.take_commands().is_empty());
    }

    #[test]
    fn example_runtime_script_compiles() {
        let engine = ScriptEngine::new(true, None);
        engine
            .rhai_engine
            .compile(include_str!("../../resources/example-script.rhai"))
            .unwrap();
    }
}
