# Rhai configuration

Niri can use `config.rhai` as its primary configuration file. If both
`~/.config/niri/config.rhai` and `~/.config/niri/config.kdl` exist, the Rhai file takes precedence.
You can also select one explicitly:

```sh
niri --config ~/.config/niri/config.rhai
niri validate --config ~/.config/niri/config.rhai
```

The Rhai program must return a `ConfigDraft` from `config([...])`. Niri renders the draft to an
in-memory KDL document and passes it through the regular configuration parser. Therefore every KDL
node, argument, property, nested section, validation rule, and `include` supported by niri is also
available from Rhai. Invalid generated configuration is rejected before it is applied.

Start from [`resources/example-config.rhai`](../resources/example-config.rhai), or use the following
mapping to convert an existing KDL configuration.

## KDL mapping

```kdl
prefer-no-csd
workspace "dev"
position x=1280 y=0
spawn-at-startup "sh" "-c" "waybar"
input {
    touchpad {
        tap
    }
}
binds {
    "Mod+T" hotkey-overlay-title="Open a Terminal" {
        spawn "foot"
    }
}
```

becomes:

```rhai
config([
    node("prefer-no-csd"),
    node("workspace", "dev"),
    node("position").prop("x", 1280).prop("y", 0),
    node("spawn-at-startup", "sh").arg("-c").arg("waybar"),
    section("input", [
        section("touchpad", [node("tap")]),
    ]),
    section("binds", [
        node("Mod+T")
            .prop("hotkey-overlay-title", "Open a Terminal")
            .child(node("spawn", "foot")),
    ]),
])
```

The configuration API is intentionally generic, so new KDL options do not require a matching Rhai
API release:

- `node(name)` creates a node without arguments.
- `node(name, value)` creates a node with one argument.
- `.arg(value)` appends another argument.
- `.prop(name, value)` appends a property.
- `.child(node)` and `.children(array)` append nested nodes.
- `section(name, array)` is shorthand for a node containing an array of children.
- `config(array)` creates the required final value.
- `env(name)` returns an environment variable or `()` when unset.
- `env(name, default)` returns an environment variable or the supplied string default.

Arguments and properties accept strings, characters, integers, finite floating-point numbers,
booleans, and `()` (rendered as KDL `#null`). Names and strings are escaped before parsing, so values
from environment variables cannot inject extra configuration nodes.

## Programming the configuration

Normal Rhai variables, functions, conditions, and loops can generate nodes:

```rhai
let workspaces = [];
for name in ["dev", "web", "chat"] {
    workspaces.push(node("workspace", name));
}

let nodes = [node("prefer-no-csd")];
for workspace in workspaces {
    nodes.push(workspace);
}

if env("NIRI_LAPTOP", "0") == "1" {
    nodes.push(section("input", [
        section("touchpad", [node("tap"), node("natural-scroll")]),
    ]));
}

config(nodes)
```

Saving `config.rhai` triggers the same live reload as KDL. KDL files referenced with
`node("include", "relative-file.kdl")` are watched too. Sibling Rhai modules can be loaded with
`import "module" as module;`; imports are resolved relative
to `config.rhai`. Module files are not yet watched independently, so touch/save the primary config
after changing one.

The evaluator permits up to 1,000,000 operations, 64 call levels, and bounded expression depth per
reload. It exposes only the configuration constructors and environment lookup above; process,
filesystem, and compositor-control functions are not available during configuration evaluation.

Runtime event scripts are a separate feature documented in [Rhai scripting](rhai-scripting.md).
