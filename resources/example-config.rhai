// Rhai can generate every node accepted by niri's KDL configuration parser.
// The returned ConfigDraft is validated by that parser before it is applied.

let terminal = env("TERMINAL", "foot");

let workspaces = [];
for name in ["dev", "web", "chat"] {
    workspaces.push(node("workspace", name));
}

let nodes = [
    section("input", [
        section("touchpad", [
            node("tap"),
            node("natural-scroll"),
        ]),
    ]),

    section("layout", [
        node("gaps", 16),
        node("center-focused-column", "never"),
        section("preset-column-widths", [
            node("proportion", 0.33333),
            node("proportion", 0.5),
            node("proportion", 0.66667),
        ]),
        section("default-column-width", [node("proportion", 0.5)]),
        section("focus-ring", [
            node("width", 4),
            node("active-color", "#7fc8ff"),
            node("inactive-color", "#505050"),
        ]),
    ]),

    section("binds", [
        node("Mod+T")
            .prop("hotkey-overlay-title", "Open a Terminal")
            .child(node("spawn", terminal)),
        node("Mod+Q").child(node("close-window")),
        node("Mod+O").child(node("toggle-overview")),
        node("Mod+H").child(node("focus-column-left")),
        node("Mod+L").child(node("focus-column-right")),
        node("Print").child(node("screenshot")),
    ]),

    section("window-rule", [
        node("match")
            .prop("app-id", "firefox$")
            .prop("title", "^Picture-in-Picture$"),
        node("open-floating", true),
    ]),

    section("script", [
        node("enable"),
        node("directory", "~/.config/niri/scripts"),
        node("reload-on-change"),
        // Opt in only when runtime scripts need to launch programs.
        node("allow-spawn"),
    ]),

    node("prefer-no-csd"),
];

for workspace in workspaces {
    nodes.push(workspace);
}

config(nodes)
