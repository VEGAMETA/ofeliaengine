# Input: actions

Game code does not ask "is W pressed?". It asks "is the player moving forward?". You
name **actions** ("jump", "move", "fire") and **bind** keys, mouse and gamepad inputs to
them. Players can rebind them; your code does not change.

## 1. Define actions

In the editor, open **Project: Settings…** from the command palette. The **Input** page
edits contexts, actions, deadzones and bindings. Select a context and an action, then type
a binding in the field or click **Listen** and press the control. For a keyboard axis, press
the requested buttons in order. A stick can bind a 2D action directly. Escape cancels listening.

Edits, undo and redo save to `settings/input.settings`. Play reads the saved map when it
starts. A map supplied through `PlayerSettings::input` takes precedence.

The file holds the actions and their bindings by context.

```text
[input version=1 id=…]

contexts["menu"].priority = 10
actions["jump"].kind = Button
actions["jump"].bindings["default"] = ["Space", "Pad.South"]
actions["move"].kind = Axis2d
actions["move"].bindings["default"] = ["KeyW, KeyS, KeyA, KeyD", "Stick.Left"]
actions["look"].kind = Axis2d
actions["look"].bindings["default"] = ["MouseMotion*0.1", "Stick.Right*4"]
actions["save"].bindings["default"] = ["ControlLeft+KeyS"]
actions["pause"].bindings["menu"] = ["Escape"]
```

A binding the file cannot read, or one that does not fit its action, is left out and
logged. **In code**, the same map:

```rust
use engine_input::{Binding, GamepadButton, InputMap, Key, MouseButton, Stick};

let mut map = InputMap::new();

let jump = map.add_button("jump")?;
map.bind(jump, Binding::button(Key::Space))?;
map.bind(jump, Binding::button(GamepadButton::South))?;   // A on Xbox, Cross on PlayStation

let walk = map.add_axis2d("move")?;
map.bind(walk, Binding::wasd())?;                          // diagonals are not faster
map.bind(walk, Binding::stick(Stick::Left))?;              // with a circular deadzone

let look = map.add_axis2d("look")?;
map.bind(look, Binding::mouse_motion(0.1))?;               // sensitivity
map.bind(look, Binding::Stick { stick: Stick::Right, scale: 4.0 })?;

let save = map.add_button("save")?;
map.bind(save, Binding::chord(&[Key::ControlLeft], Key::KeyS))?; // does not also press S
```

- **Keys are named by position** on a US keyboard (`KeyW`, `Space`). `KeyW` is the key
  above `KeyS` on every layout, so WASD works on AZERTY too.
- **Binding the same input to two actions** in one context is an error. The same key
  with a modifier (`Shift+Space`) is a different input.

## 2. Read actions

**In the player** (`engine_app`), give it the map and read the world's `Input` resource:

```rust
let settings = PlayerSettings {
    input: Some(map),
    ..PlayerSettings::default()
};

// Game::tick: the tick's view, sampled by the player just before the tick.
fn tick(&mut self, world: &mut World, dt: f32) {
    let input = world.resource::<engine_input::Input>().unwrap();
    if input.tick().just_pressed("jump") { /* start the jump */ }
    let [x, y] = input.tick().vector("move");
}

// Game::present: the frame's view (the camera, the UI).
fn present(&mut self, world: &mut World, alpha: f32) {
    let [dx, dy] = world.resource::<engine_input::Input>().unwrap().frame().vector("look");
}
```

- The player reads raw keyboard and mouse input on its own thread, with timestamps, and
  polls XInput gamepads every frame.
- When the window loses the focus, everything held is released: no key stays down
  because its key-up went to another window.
- Rebinding is `world.resource_mut::<Input>().unwrap().edit_map(|map| ...)` (section 4).

Without the player, drive `Input` yourself:

```rust
use engine_input::Input;

let mut input = Input::new(map);

// Every frame, feed the events (the engine does this for you).
input.handle(&event);

// Every simulation tick:
let tick = input.sample_tick(now);
if tick.just_pressed(jump) { /* start the jump */ }
let [x, y] = tick.vector(walk);             // −1..1, +y is forward/up
let [dx, dy] = tick.vector(look);           // mouse counts × sensitivity this tick

// Or by name, like Godot:
if input.tick().pressed("jump") { /* ... */ }
```

| Method | Meaning |
|---|---|
| `pressed` | held now (axes: moved past the deadzone) |
| `just_pressed` | pressed in this tick, not in the previous one |
| `just_released` | released in this tick |
| `strength` | 0..1 for buttons (analog triggers give partial values) |
| `axis` | −1..1 for one-dimensional axes |
| `vector` | `[x, y]` for two-dimensional axes |
| `press_fraction` | when in the tick the press happened (0..1) |

- **Ticks never lose a press.** A tap shorter than one tick is `pressed` and
  `just_pressed` for exactly one tick.
- **Rendering and UI:** use `input.sample_frame(now)` and `input.frame()`. They see
  presses as soon as a frame is drawn, independent of the tick rate.

## 3. Contexts: menus, vehicles, modes

```rust
let driving = map.add_context("driving", 10)?;   // higher priority than the default (0)
let brake = map.add_button("brake")?;
map.bind(brake, Binding::button(Key::Space))?;   // bound in "driving"
// ...
input.set_context_enabled(driving, true);        // Space now brakes instead of jumping
```

- While a context is enabled, the inputs it binds are hidden from lower-priority
  contexts.
- Inputs it does not bind keep working: the mouse still aims.
- Enabling and disabling costs nothing measurable. Do it whenever the mode changes.

## 4. Rebinding

```rust
input.edit_map(|map| map.rebind(jump, 0, Binding::button(Key::KeyF)))?;
```

`rebind` refuses a conflict and tells you which action already uses the input, so your
settings menu can ask the player what to do.

Call `input.start_binding_capture(ActionKind::Button)` when the player starts choosing a
control. In later frames, `take_captured_binding()` returns the binding once. Escape
or losing focus cancels the capture. A 1D axis can take an analog axis or two buttons
in negative/positive order. A 2D axis can take a stick or four buttons in up, down, left,
right order.

Use `InputMap::rebind_many` to exchange controls between actions. It validates the
resulting map before applying any of the replacements.

For the game player's settings menu, call
`engine_app::input_user::rebind(world, "jump", 0, binding)` after accepting a binding.
It persists the change in `input.user` in the game's save folder and applies it to
the current map. Index 0 is the first authored binding of that action. The next
launch layers the saved changes over the defaults. The file identifies a binding by
its action, context and original control, so reordering defaults preserves the change.
`engine_app::input_user::reset(world)` restores the authored bindings.

In a Luau settings menu, start the capture with `input.listen("jump")` when the
player selects the binding field. Poll `input.take_binding()` from `on_frame` while
the field is open.

```luau
local binding, pending = input.take_binding()
if binding then
    local ok, reason = input.rebind("jump", binding)
    if not ok then
        warn(reason or "Could not save the binding")
    end
elseif not pending then
    -- Close the binding field after cancellation.
end
```

`input.rebind(action, binding, index?)` takes the same binding text as the project
file. Its index starts at 1 and defaults to the first authored binding.
`input.reset()` restores the defaults. Both calls return success and an optional
error message. Use `input.cancel_listen()` to cancel when closing the menu.

## 5. Local multiplayer

Give each player their own `Input` and the devices they use:

```rust
use engine_input::DeviceFilter;

player_one.set_devices(DeviceFilter { keyboard: true, mouse: true, gamepads: 0b01 });
player_two.set_devices(DeviceFilter::gamepad(1));
```

## 6. Networking

A tick's state is the command the client sends to the server (see the networking model,
ADR 0019):

```rust
let mut bytes = Vec::new();
tick.encode(&map, &mut bytes);      // a few bytes; one bit per released action
server_state.decode(&map, &bytes)?; // exactly the values the client used
```

Values are quantized when sampled, so a predicting client and the server compute with
identical numbers.

## 7. Gamepads

Xbox-compatible controllers work through XInput, up to four at a time. Wider controller
support (PlayStation, Switch, generic HID pads with automatic button mapping) is planned.
