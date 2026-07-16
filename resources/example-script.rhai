// Place this file in the directory configured by `script { directory "..." }`.

// This hook decides initial placement before the window enters the layout.
fn before_window_map(window, state, ctx) {
    if window.app_id == "org.gnome.Calculator" {
        return #{ floating: true, width: "500", height: 600 };
    }
}

fn on_window_open(event, state, ctx) {
    let window = ctx.window(event.id);
    // Runtime policy can inspect current metadata and queue id-targeted niri actions.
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
        ctx.set_material("obsidian-glass");
    }
}

fn on_focus_changed(event, state, ctx) {
    let window = ctx.focused_window();
    if window != () && window.urgent {
        window.set_urgent(false);
    }
    if window != () {
        window.animate_effect("bloom", 0.0, 0.25, 180, "ease-out");
    }
}

// All actions can be allowed, cancelled, or replaced before execution.
fn before_action(event, state, ctx) {
    false
}

// Runtime key policies run before static binds. An action string consumes the key.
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

// Returning consume=true on begin captures every update/end event from this gesture.
fn on_gesture(event, state, ctx) {
    if event.gesture == "swipe" && event.phase == "begin" && event.fingers == 4 {
        return #{ consume: true, action: "toggle-overview" };
    }
    false
}

fn on_config_reloaded(event, ctx) {
    ctx.set_interval("status", 60_000);
    ctx.trace(`${ctx.columns().len()} columns; ${ctx.materials().len()} materials`);
}

fn on_timer(event, state, ctx) {
    if event.name == "status" {
        hud(`${ctx.windows().len()} windows on ${state.workspace}`);
    }
}

fn on_event(event, state, ctx) {
    // This generic fallback runs for events without a matching named callback above.
    if event.kind == "SafeModeToggled" && !event.active {
        hud(`scripts active; ${ctx.windows().len()} windows`);
    }
}
