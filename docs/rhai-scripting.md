# Rhai scripting

This page covers event-driven scripts that run after niri starts. To replace the primary KDL
configuration with Rhai, see [Rhai configuration](rhai-configuration.md).

Enable scripts and point niri at a directory containing `.rhai` files:

```kdl
script {
    enable
    directory "~/.config/niri-liquid/scripts"
    reload-on-change
    allow-spawn
}
```

`~` at the start of the directory is expanded to the current user's home directory. Scripts are
compiled at startup and can be reloaded with `niri msg scripts reload`. A script can use
`import "helpers" as helpers;` to load `helpers.rhai` from the configured script directory.
With `reload-on-change`, niri polls all `.rhai` files in that directory (including imported
modules) and atomically reloads the script set when one changes.
`allow-spawn` opts this script directory into process-launching actions; it is disabled by default.

## Script API

The generic entry point is `on_event`. It may take the event alone, the event and a compositor
state snapshot, or a third typed compositor context:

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

For runtime policies, use a named lifecycle callback. A matching named callback takes precedence
over `on_event` for that event:

```rhai
fn on_window_open(event, state, ctx) {
    let window = ctx.window(event.id);
    if window.app_id == "firefox" && window.title.contains("Picture-in-Picture") {
        window.set_floating(true);
        window.set_width("640");
        window.set_height("360");
        window.move_to_output("eDP-1");
        window.center();
    }
}

fn on_workspace_changed(event, ctx) {
    if event.workspace == "gaming" {
        ctx.set_animation_profile("fast");
    }
}
```

`on_window_open` may also return a policy map. This is useful when the script only needs to decide
placement rather than issue a sequence of calls:

```rhai
fn on_window_open(event, state, ctx) {
    if event.app_id == "org.gnome.Calculator" {
        return #{
            floating: true,
            focus: true,
            width: "500",
            height: "600",
            workspace: "tools",
            output: "eDP-1",
        };
    }
}
```

Supported policy keys are `focus`, `floating`, `fullscreen`, `urgent`, `workspace`, `output`,
`width`, and `height`. Returning `false` rejects the newly opened window by closing it. Policy
actions run immediately after the callback through the same queued action path.

For decisions that must happen before the window enters the layout, use `before_window_map`. It
receives a metadata map, optionally followed by `ctx` or by `state, ctx`, and returns `()`, a
boolean, or a policy map:

```rhai
fn before_window_map(window, state, ctx) {
    if window.app_id == "org.gnome.Calculator" {
        return #{
            floating: true,
            focus: false,
            workspace: "tools",
            width: "500",
            height: 600,
            full_width: false,
        };
    }
}
```

The metadata fields are `app_id`, `title`, `pid`, `floating`, and `output`. Policy keys are
`accept`, `floating`, `focus`, `workspace`, `output`, `width`, `height`, and `full_width`. An
explicit workspace/output beats parent-window placement. Returning `false` requests that the
client close before it is added to the layout.

See [`resources/example-script.rhai`](../resources/example-script.rhai) for a complete starting
point.

## Lifecycle callbacks

Named callbacks currently include:

- `on_window_open`, `on_window_close`, `on_focus_changed`, `on_workspace_changed`
- `on_config_reloaded`, `on_action_dispatched`
- `on_material_changed`, `on_animation_profile_changed`, `on_performance_profile_changed`
- `on_special_workspace_toggled`, `on_safe_mode_toggled`
- `on_timer`

They accept `(event)`, `(event, ctx)`, or `(event, state, ctx)`. `on_event` retains its compatible
forms `(event)`, `(event, state)`, and adds `(event, state, ctx)`. Window-open and window-close events
contain `id`, `app_id`, and `title`. Workspace and focus events are emitted automatically when the
active compositor state changes.

## Typed runtime API

The context exposes immutable snapshots with methods that queue actions against stable ids:

- `ctx.windows()`, `ctx.window(id)`, `ctx.focused_window()`
- `ctx.columns()`, `ctx.column(workspace_id, index)`, `ctx.focused_column()`
- `ctx.workspaces()`, `ctx.workspace(name)`, `ctx.workspace(id)`
- `ctx.outputs()`, `ctx.output(name)`
- `ctx.materials()`, `ctx.animation_profiles()`, `ctx.rule_trace()`
- `ctx.focus_workspace(name)`, `ctx.focus_output(name)`
- `ctx.toggle_overview()`, `ctx.toggle_special_workspace(name)`
- `ctx.set_animation_profile(name)`, `ctx.set_material(name)`
- `ctx.batch([action, ...])` to validate a sequence before queueing it
- `ctx.launch([program, arg, ...])`, `ctx.launch_sh(command)` when `allow-spawn` is configured

A `Window` exposes `id`, `title`, `app_id`, `pid`, `workspace_id`, `output`, `focused`, `floating`,
`urgent`, `fullscreen`, `width`, `height`, `column_index`, and `tile_index`. Column and tile indices
are one-based; both are zero for floating windows. Its operations are:

- `focus()`, `close()`, `center()`, `toggle_fullscreen()`, `toggle_floating()`
- `set_floating(bool)`, `set_urgent(bool)`
- `move_to_workspace(name)`, `move_to_output(name)`
- `set_width(change)`, `set_height(change)`, using niri sizes such as `640`, `50%`, or `+10%`
- `apply_material(name)`

A `Workspace` exposes `id`, `index`, `name`, `output`, `active`, `focused`, `urgent`, `window_ids`
and supports `focus()`, `move_to_output(name)`, `move_to_index(index)`, `set_name(name)`, and
`center_columns()`. An `Output` exposes `name`, `width`, `height`, `scale`, `focused`, `workspace`
and `focus()`.

A `Column` exposes `id`, `workspace_id`, `index`, `output`, `width`, `focused`, and `window_ids`.
Its operations follow niri's scrolling layout vocabulary:

- `focus()`, `center()`, `expand()`, `toggle_tabbed()`
- `set_width(change)`, `set_display("normal" | "tabbed")`
- `move_left()`, `move_right()`, `move_to_first()`, `move_to_last()`, `move_to_index(index)`
- `move_to_workspace(name)`, `move_to_output(name)`

Column snapshots and indices can become stale after a layout action, so fetch the column again
before a later, separately scheduled operation. Targeted column operations are compiled into
existing niri actions: they focus the snapshot's workspace and column, then perform the requested
operation. This keeps scripts inside niri's layout invariants instead of exposing raw coordinates.

Outputs also support runtime configuration through the existing transient-output path:

- `enable()`, `disable()`, `set_scale(number)`, `set_auto_scale()`
- `set_position(x, y)`, `set_auto_position()`
- `set_mode(width, height)` or `set_mode(width, height, refresh_hz)`
- `set_vrr(enabled, on_demand)`, `set_max_bpc(6 | 8 | 10 | 12 | 14 | 16)`
- `set_transform("normal" | "90" | "180" | "270" | "flipped" | ...)`

These changes are runtime overrides and are not written back to `config.rhai` or `config.kdl`.

## Dynamic keys and gestures

`on_key(event, state, ctx)` runs before normal configured key bindings. The event contains `key`,
`raw_key`, `pressed`, `ctrl`, `shift`, `alt`, `super`, and `mod`. It may return:

- `false` or `()` to continue normal processing
- `true` to consume the key
- an action string to consume the key and queue that action
- `#{ consume: bool, action: "..." }` to control both independently

```rhai
fn on_key(event, state, ctx) {
    if event.pressed && event.mod && event.key == "F11" {
        let column = ctx.focused_column();
        if column != () {
            column.set_width("60%");
            column.set_display("tabbed");
        }
        return true;
    }
    if event.pressed && event.mod && event.key == "F12" {
        return "toggle-overview";
    }
    false
}
```

`on_gesture(event, state, ctx)` uses the same return contract. It receives `swipe`, `pinch`, and
`hold` gestures. Every event has `gesture` and `phase`; begin events include `fingers`, update events
include deltas and pinch scale/rotation, and end events include `cancelled`. Consuming a begin event
captures that gesture through its update and end phases and suppresses niri's default gesture.

```rhai
fn on_gesture(event, state, ctx) {
    if event.gesture == "swipe" && event.phase == "begin" && event.fingers == 4 {
        return #{ consume: true, action: "toggle-overview" };
    }
    false
}
```

Input callbacks use the same operation budget and rollback behavior as lifecycle callbacks. They
run synchronously, so expensive loops should not be used there.

`before_action(event, state, ctx)` intercepts every compositor `Action` after the lock-screen
guard and before it runs. `event.kind` is the Rust action variant name and `event.debug` contains
its complete debug representation. Common argument-bearing actions also expose typed values in
`event.args`, including workspace references, window ids, output names, sizes, and profile names.
It has the same return contract as `on_key`: return `true` to cancel, an action string to replace,
or `false`/`()` to continue. Actions queued by scripts bypass this hook once, which prevents
replacement loops.

`ctx.batch()` parses and validates every action before any are queued, then queues them
consecutively. The compositor still executes the actions in order; it is not a rollback transaction.

## Timers

Use `ctx.set_timeout(name, milliseconds)` for a one-shot timer or
`ctx.set_interval(name, milliseconds)` for a repeating timer. Scheduling the same name again
replaces the previous timer owned by that script. `ctx.cancel_timer(name)` cancels it.

```rhai
fn on_config_reloaded(event, ctx) {
    ctx.set_interval("status", 60_000);
}

fn on_timer(event, state, ctx) {
    if event.name == "status" {
        hud(`${ctx.windows().len()} windows`);
    }
}
```

Timers are isolated by script and cleared when scripts reload.

Each script also has a small persistent key-value store: `ctx.get(key)`, `ctx.get(key, default)`,
`ctx.set(key, value)`, and `ctx.remove(key)`. It survives callbacks and script reloads for the life
of the compositor and is isolated by script name. At most 256 keys may be stored per script. This
is useful for accumulating gesture deltas or maintaining mode state without executing Rhai every
frame.

## Runtime rendering parameters

`window.set_effect(name, value)` changes that window's live background-effect parameters
without running Rhai in the render loop. Boolean parameters are `xray`, `blur`, `liquid`, and
`foreground-liquid`. Numeric parameters are `noise`, `saturation`, `refraction`, `edge-highlight`,
`specular`, `chromatic-aberration`, `foreground-refraction`,
`foreground-chromatic-aberration`, and `bloom`. Underscores may be used instead of hyphens.

```rhai
fn on_focus_changed(event, state, ctx) {
    let window = ctx.focused_window();
    if window != () {
        window.set_effect("liquid", true);
        window.set_effect("refraction", 0.7);
        window.set_effect("bloom", 0.25);
    }
}
```

Values are converted to shader uniforms by the existing Rust render path; Rhai is only invoked
when the policy changes a parameter.

Numeric effects can also be animated without executing Rhai per frame:

```rhai
window.animate_effect("bloom", 0.0, 0.8, 250);
window.animate_effect("refraction", 0.2, 0.9, 400, "ease-out");
```

The final argument may be `linear`, `ease-in`, `ease-out`, or `ease-in-out`. Starting another
animation for the same window and parameter replaces the previous one; interpolation runs in the
native animation tick.

The legacy state map now also contains `windows`, `workspaces`, and `outputs` arrays with the same
snapshot fields. Typed actions are constructed as Rust `Action` values rather than reparsed command
strings. If a callback fails, every action queued by that callback is rolled back.

The following native functions are available:

- `dispatch(action)`: queue one niri action and return whether it was accepted. The action uses KDL
  action syntax, such as `toggle-overview`, `focus-workspace "dev"`, or `set-window-width "50%"`.
- `hud(message)`: show a message in the mode HUD and return whether it was accepted.
- `get_state()`: return the current state snapshot. This is useful from the one-argument
  `on_event(event)` form.

For compatibility with the initial scripting prototype, a script without `on_event` is executed at
top level for each event with `event` and `state` variables in scope.

The state map contains:

- `safe_mode`, `overview_open`
- `output`, `workspace`
- `focused_window.id`, `focused_window.floating` when a window is focused
- `animation_profile`, `material`, `performance_profile`
- `capabilities`

Scripts may queue at most 64 commands at a time, HUD messages are limited to 512 characters, and an
invocation is limited to 10,000 Rhai operations. Spawning processes is denied by the default script
permissions. Safe mode suppresses script execution and drops queued script commands.

Use `ctx.trace(message)` for bounded diagnostic logging. `niri msg scripts trace` shows recent trace
messages. `niri msg scripts list`, `niri msg scripts reload`, and `niri msg scripts errors` inspect
the engine; the errors command includes compile errors and recent runtime or action-dispatch errors.
