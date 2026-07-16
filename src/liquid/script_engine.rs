//! Rhai ScriptEngine — lightweight scripting for niri-liquid.
//!
//! Scripts receive StateBus events via `on_event(e)` and can call
//! `dispatch()` and `hud()` to interact with the compositor.
//!
//! Scripts run in a sandboxed Rhai environment with configurable permissions.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rhai::{Dynamic, Engine, ImmutableString, Map, Scope, AST};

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
}

#[derive(Debug)]
struct ApiContext {
    script: String,
    permissions: ScriptPermissions,
    state: Map,
    commands: VecDeque<ScriptCommand>,
}

impl Default for ApiContext {
    fn default() -> Self {
        Self {
            script: String::new(),
            permissions: ScriptPermissions::denied(),
            state: Map::new(),
            commands: VecDeque::new(),
        }
    }
}

const MAX_PENDING_COMMANDS: usize = 64;
const MAX_RUNTIME_ERRORS: usize = 64;
const MAX_HUD_MESSAGE_LEN: usize = 512;

/// The Rhai script engine.
pub struct ScriptEngine {
    rhai_engine: Engine,
    scripts: Vec<LoadedScript>,
    script_dir: Option<PathBuf>,
    enabled: bool,
    api_context: Arc<Mutex<ApiContext>>,
    runtime_errors: Mutex<Vec<String>>,
    /// Errors from the last load/reload.
    pub last_errors: Vec<String>,
}

impl ScriptEngine {
    /// Create a new script engine.
    pub fn new(enabled: bool, script_dir: Option<PathBuf>) -> Self {
        let mut rhai_engine = Engine::new();
        // Limit operation count to prevent infinite loops.
        rhai_engine.set_max_operations(10_000);

        let api_context = Arc::new(Mutex::new(ApiContext::default()));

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
            last_errors: Vec::new(),
        }
    }

    /// Load all `.rhai` scripts from the configured directory.
    pub fn load_scripts(&mut self) {
        self.scripts.clear();
        self.last_errors.clear();
        self.runtime_errors.lock().unwrap().clear();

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
                            permissions: ScriptPermissions::default(),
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
    }

    /// Reload all scripts from disk.
    pub fn reload(&mut self) {
        self.load_scripts();
    }

    /// Dispatch a StateBus event to all matching scripts' `on_event(e)` callbacks.
    pub fn dispatch_event(&self, event: &LiquidEvent, state: &Map) {
        if !self.enabled {
            return;
        }

        let event_map = event_to_map(event);

        for script in &self.scripts {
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

            let callback_arity = script
                .ast
                .iter_functions()
                .find(|function| function.name == "on_event" && function.params.len() <= 2)
                .map(|function| function.params.len());

            // Prefer the documented callback form. Scripts written for the earlier prototype,
            // which used top-level `event` statements, continue to work as a fallback.
            let result = match callback_arity {
                Some(1) => self
                    .rhai_engine
                    .call_fn::<Dynamic>(&mut scope, &script.ast, "on_event", (event_map.clone(),))
                    .map(drop),
                Some(2) => self
                    .rhai_engine
                    .call_fn::<Dynamic>(
                        &mut scope,
                        &script.ast,
                        "on_event",
                        (event_map.clone(), state.clone()),
                    )
                    .map(drop),
                _ => {
                    scope.push("event", event_map.clone());
                    self.rhai_engine.run_ast_with_scope(&mut scope, &script.ast)
                }
            };

            if let Err(err) = result {
                warn!("script {}: runtime error: {}", script.name, err);
                self.record_error(format!("{}: runtime error: {err}", script.name));
                self.api_context
                    .lock()
                    .unwrap()
                    .commands
                    .truncate(command_checkpoint);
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
        LiquidEvent::WorkspaceChanged { .. } => "WorkspaceChanged",
        LiquidEvent::SpecialWorkspaceToggled { .. } => "SpecialWorkspaceToggled",
        LiquidEvent::SafeModeToggled { .. } => "SafeModeToggled",
        LiquidEvent::ConfigReloaded => "ConfigReloaded",
        LiquidEvent::ActionDispatched { .. } => "ActionDispatched",
    }
}

// ── Script KDL config ────────────────────────────────────────────────

/// KDL config for a script definition.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptConfig {
    pub enable: bool,
    pub directory: Option<String>,
    pub reload_on_change: bool,
}

impl Default for ScriptConfig {
    fn default() -> Self {
        Self {
            enable: false,
            directory: None,
            reload_on_change: false,
        }
    }
}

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
}
