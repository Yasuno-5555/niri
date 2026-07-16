# Rhai scripting

Enable scripts and point niri at a directory containing `.rhai` files:

```kdl
script {
    enable
    directory "~/.config/niri-liquid/scripts"
}
```

`~` at the start of the directory is expanded to the current user's home directory. Scripts are
compiled at startup and can be reloaded with `niri msg scripts reload`.

## Script API

The preferred entry point is `on_event`. It may take the event alone, or the event and a compositor
state snapshot:

```rhai
fn on_event(event, state) {
    if event.kind == "SpecialWorkspaceToggled" {
        hud(`scratch: ${event.name}`);
    }

    if event.kind == "SafeModeToggled" && !event.active {
        dispatch("toggle-overview");
    }

    if state.workspace == "chat" {
        // Action arguments use the same KDL syntax as niri key bindings.
        dispatch(`focus-workspace "dev"`);
    }
}
```

The following native functions are available:

- `dispatch(action)`: queue one niri action and return whether it was accepted. The action uses KDL
  action syntax, such as `toggle-overview`, `focus-workspace "dev"`, or `set-window-width "50%"`.
- `hud(message)`: show a message in the mode HUD and return whether it was accepted.
- `get_state()`: return the current state snapshot. This is useful from the one-argument
  `on_event(event)` form.

For compatibility with the initial scripting prototype, a script without `on_event` is executed at
top level for each event with `event` and `state` variables in scope.

The state map currently contains:

- `safe_mode`, `overview_open`
- `output`, `workspace`
- `focused_window.id`, `focused_window.floating` when a window is focused
- `animation_profile`, `material`, `performance_profile`
- `capabilities`

Scripts may queue at most 64 commands at a time, HUD messages are limited to 512 characters, and an
invocation is limited to 10,000 Rhai operations. Spawning processes is denied by the default script
permissions. Safe mode suppresses script execution and drops queued script commands.

Use `niri msg scripts list`, `niri msg scripts reload`, and `niri msg scripts errors` to inspect the
engine. The errors command includes both compile errors and recent runtime or action-dispatch errors.
