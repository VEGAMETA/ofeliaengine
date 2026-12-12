//! The Project Settings tab and its Input page (ADR 0127).

use std::path::{Path, PathBuf};
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use engine_app::project_settings::{
    ActionKindSetting, ActionSettings, ContextSettings, InputSettings,
};
use engine_input::{Binding, ButtonSource, Key, MouseButton};
#[cfg(windows)]
use engine_input::{EventKind, GamepadAxis, Stick};
use engine_platform::window::{MouseButton as WindowButton, WindowEventKind};
use engine_scene::AssetId;

use crate::project_physics::ProjectPhysics;

const DEFAULT: &str = "default";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Page {
    Input,
    Physics,
    Navigation,
    Lighting,
}

/// What a control in the project settings tab asked for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Edit {
    Show,
    Close,
    Page(Page),
    Physics(crate::project_physics::Edit),
    Navigation(crate::navigation::Edit),
    Lighting(crate::lighting::Edit),
    Context(String),
    Action(String),
    AddContext,
    AddAction,
    RenameContext,
    RenameAction,
    RemoveContext,
    RemoveAction,
    Priority,
    Enabled,
    BlocksLower,
    Kind(ActionKindSetting),
    Deadzone,
    Binding(Option<usize>),
    RemoveBinding(usize),
    Listen(Option<usize>),
    Reload,
}

/// A pointer press can commit a text field while also activating a button.
#[derive(Default)]
pub(crate) struct Edits {
    pub(crate) field: Option<Edit>,
    pub(crate) button: Option<Edit>,
}

/// The project's authored map and the state of its tab. Edits are saved as complete
/// files. Each successful edit, including a capture, is one undo step.
pub(crate) struct ProjectSettings {
    path: PathBuf,
    id: AssetId,
    disk: Option<String>,
    before: Vec<InputSettings>,
    after: Vec<InputSettings>,
    listening: Option<Listen>,
    pub(crate) opened: bool,
    pub(crate) active: bool,
    pub(crate) page: Page,
    pub(crate) physics: ProjectPhysics,
    pub(crate) navigation: crate::navigation::ProjectNavigation,
    pub(crate) lighting: crate::lighting::ProjectLighting,
    pub(crate) settings: InputSettings,
    pub(crate) context: String,
    pub(crate) action: String,
    pub(crate) priority: String,
    pub(crate) deadzone: String,
    pub(crate) issue: String,
    pub(crate) error: String,
}

impl ProjectSettings {
    pub(crate) fn open(root: &Path) -> Self {
        let path = root.join(InputSettings::PATH);
        let (settings, id, disk, error) = match load(&path) {
            Ok((settings, id, disk)) => (settings, id, disk, String::new()),
            Err(error) => (InputSettings::default(), AssetId::new(), None, error),
        };
        let mut page = Self {
            path,
            id,
            disk,
            before: Vec::new(),
            after: Vec::new(),
            listening: None,
            opened: true,
            active: true,
            page: Page::Input,
            physics: ProjectPhysics::open(root),
            navigation: crate::navigation::ProjectNavigation::open(root),
            lighting: crate::lighting::ProjectLighting::open(root),
            settings,
            context: DEFAULT.into(),
            action: String::new(),
            priority: String::new(),
            deadzone: String::new(),
            issue: String::new(),
            error,
        };
        page.changed();
        page
    }

    pub(crate) fn hide(&mut self) {
        self.active = false;
        self.listening = None;
    }

    pub(crate) fn close(&mut self) {
        self.opened = false;
        self.hide();
    }

    pub(crate) fn selected(&self) -> Option<&ActionSettings> {
        self.settings.actions.get(&self.action)
    }

    pub(crate) fn bindings(&self) -> &[String] {
        self.selected()
            .and_then(|action| action.bindings.get(&self.context))
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn edit(&mut self, edit: Edit, value: &str) {
        match edit {
            Edit::Page(page) => {
                self.page = page;
                self.listening = None;
                return;
            }
            Edit::Physics(edit) => {
                self.physics.edit(edit, value);
                return;
            }
            Edit::Navigation(edit) => {
                self.navigation.edit(edit, value);
                return;
            }
            Edit::Lighting(edit) => {
                self.lighting.edit(edit, value);
                return;
            }
            _ => {}
        }
        self.error.clear();
        if let Err(e) = self.try_edit(edit, value) {
            self.error = e;
        }
    }

    fn try_edit(&mut self, edit: Edit, value: &str) -> Result<(), String> {
        self.listening = None;
        let value = value.trim();
        match edit {
            Edit::Context(name) => {
                self.context = name;
                self.select();
                return Ok(());
            }
            Edit::Action(name) => {
                self.action = name;
                self.select();
                return Ok(());
            }
            Edit::Listen(index) => {
                if let Some(action) = self.selected() {
                    self.listening = Some(Listen::new(action.kind, index));
                }
                return Ok(());
            }
            Edit::Reload => {
                let (settings, id, disk) = load(&self.path)?;
                if disk != self.disk {
                    self.settings = settings;
                    self.id = id;
                    self.disk = disk;
                    self.before.clear();
                    self.after.clear();
                    self.changed();
                }
                return Ok(());
            }
            _ => {}
        }

        let mut settings = self.settings.clone();
        let mut context = self.context.clone();
        let mut action = self.action.clone();
        match edit {
            Edit::AddContext => {
                context = next_name("context", |name| settings.contexts.contains_key(name));
                settings
                    .contexts
                    .insert(context.clone(), ContextSettings::default());
            }
            Edit::AddAction => {
                action = next_name("action", |name| settings.actions.contains_key(name));
                settings
                    .actions
                    .insert(action.clone(), ActionSettings::default());
            }
            Edit::RenameContext if context != DEFAULT && value != context => {
                valid_name(value)?;
                if value == DEFAULT || settings.contexts.contains_key(value) {
                    return Err(format!("Context ‘{value}’ already exists"));
                }
                if let Some(settings_for_context) = settings.contexts.remove(&context) {
                    settings.contexts.insert(value.into(), settings_for_context);
                    for action in settings.actions.values_mut() {
                        if let Some(bindings) = action.bindings.remove(&context) {
                            action
                                .bindings
                                .entry(value.into())
                                .or_default()
                                .extend(bindings);
                        }
                    }
                    context = value.into();
                }
            }
            Edit::RenameAction if value != action => {
                valid_name(value)?;
                if settings.actions.contains_key(value) {
                    return Err(format!("Action ‘{value}’ already exists"));
                }
                if let Some(settings_for_action) = settings.actions.remove(&action) {
                    settings.actions.insert(value.into(), settings_for_action);
                    action = value.into();
                }
            }
            Edit::RemoveContext if context != DEFAULT => {
                settings.contexts.remove(&context);
                for action in settings.actions.values_mut() {
                    action.bindings.remove(&context);
                }
                context = DEFAULT.into();
            }
            Edit::RemoveAction => {
                settings.actions.remove(&action);
            }
            Edit::Priority | Edit::Enabled | Edit::BlocksLower if context != DEFAULT => {
                let Some(c) = settings.contexts.get_mut(&context) else {
                    return Ok(());
                };
                match edit {
                    Edit::Priority => {
                        c.priority = value
                            .parse()
                            .map_err(|_| "Enter a whole number for priority")?;
                    }
                    Edit::Enabled => c.enabled = !c.enabled,
                    Edit::BlocksLower => c.blocks_lower = !c.blocks_lower,
                    _ => {}
                }
            }
            Edit::Kind(kind) => {
                if let Some(a) = settings.actions.get_mut(&action) {
                    a.kind = kind;
                }
            }
            Edit::Deadzone => {
                if let Some(a) = settings.actions.get_mut(&action) {
                    let deadzone = value
                        .parse::<f32>()
                        .ok()
                        .filter(|n| (0.0..=0.99).contains(n))
                        .ok_or("Enter a deadzone from 0 to 0.99")?;
                    a.deadzone = deadzone;
                }
            }
            Edit::Binding(index) if !value.is_empty() => {
                let Some(a) = settings.actions.get_mut(&action) else {
                    return Ok(());
                };
                let binding = Binding::parse(value).map_err(|e| e.to_string())?;
                let list = a.bindings.entry(context.clone()).or_default();
                if let Some(index) = index {
                    let Some(old) = list.get_mut(index) else {
                        return Ok(());
                    };
                    *old = binding.to_text();
                } else {
                    list.push(binding.to_text());
                }
                let (_, mut old_problems) = self.settings.to_map();
                let (_, problems) = settings.to_map();
                for problem in problems {
                    if let Some(index) = old_problems.iter().position(|old| *old == problem) {
                        old_problems.swap_remove(index);
                    } else {
                        return Err(problem);
                    }
                }
            }
            Edit::RemoveBinding(index) => {
                if let Some(a) = settings.actions.get_mut(&action)
                    && let Some(list) = a.bindings.get_mut(&context)
                    && index < list.len()
                {
                    list.remove(index);
                    if list.is_empty() {
                        a.bindings.remove(&context);
                    }
                }
            }
            _ => {}
        }
        if settings != self.settings {
            self.write(&settings)?;
            self.before
                .push(std::mem::replace(&mut self.settings, settings));
            self.after.clear();
            self.context = context;
            self.action = action;
            self.changed();
        }
        Ok(())
    }

    fn write(&mut self, settings: &InputSettings) -> Result<(), String> {
        if read_settings(&self.path)? != self.disk {
            return Err("Input settings changed on disk. Reload before editing.".into());
        }
        let text = settings.to_text(self.id);
        crate::session::write_whole(&self.path, text.as_bytes(), 0, Duration::ZERO)?;
        self.disk = Some(text);
        Ok(())
    }

    pub(crate) fn history(&mut self, undo: bool) {
        if self.page == Page::Physics {
            self.physics.history(undo);
            return;
        }
        if self.page == Page::Navigation {
            self.navigation.history(undo);
            return;
        }
        if self.page == Page::Lighting {
            self.lighting.history(undo);
            return;
        }
        self.listening = None;
        self.error.clear();
        let history = if undo { &self.before } else { &self.after };
        let Some(next) = history.last().cloned() else {
            return;
        };
        if let Err(e) = self.write(&next) {
            self.error = e;
            return;
        }
        let old = std::mem::replace(&mut self.settings, next);
        if undo {
            self.before.pop();
            self.after.push(old);
        } else {
            self.after.pop();
            self.before.push(old);
        }
        self.changed();
    }

    fn changed(&mut self) {
        self.issue = self
            .settings
            .to_map()
            .1
            .into_iter()
            .next()
            .unwrap_or_default();
        self.select();
    }

    fn select(&mut self) {
        if !self.settings.contexts.contains_key(&self.context) {
            self.context = DEFAULT.into();
        }
        if !self.settings.actions.contains_key(&self.action) {
            self.action = self
                .settings
                .actions
                .keys()
                .next()
                .cloned()
                .unwrap_or_default();
        }
        self.priority = self
            .settings
            .contexts
            .get(&self.context)
            .map_or_else(String::new, |c| c.priority.to_string());
        self.deadzone = self
            .selected()
            .map_or_else(String::new, |a| a.deadzone.to_string());
    }

    pub(crate) fn listen_hint(&self) -> Option<&'static str> {
        self.listening.as_ref().map(Listen::hint)
    }

    /// Captures the event before it reaches any editor shortcut. Movement and focus events
    /// still reach the editor, and losing focus cancels the listen.
    pub(crate) fn event(&mut self, kind: &WindowEventKind) -> bool {
        let Some(listen) = &mut self.listening else {
            return false;
        };
        let binding = match *kind {
            WindowEventKind::Key {
                scancode,
                extended,
                repeat,
                pressed,
                ..
            } => {
                let Some(key) = Key::from_scancode(scancode, extended) else {
                    return true;
                };
                if pressed && key == Key::Escape {
                    self.listening = None;
                    return true;
                }
                if repeat {
                    return true;
                }
                listen.key(key, pressed)
            }
            WindowEventKind::MouseButton {
                button,
                pressed: true,
            } => {
                let button = match button {
                    WindowButton::Left => MouseButton::Left,
                    WindowButton::Right => MouseButton::Right,
                    WindowButton::Middle => MouseButton::Middle,
                    WindowButton::X1 => MouseButton::Back,
                    WindowButton::X2 => MouseButton::Forward,
                };
                listen.button(button.into())
            }
            WindowEventKind::Wheel { y, .. } if y != 0.0 => listen.button(if y > 0.0 {
                ButtonSource::WheelUp
            } else {
                ButtonSource::WheelDown
            }),
            WindowEventKind::Focused(false) => {
                self.listening = None;
                return false;
            }
            WindowEventKind::Char(_) => return true,
            _ => return false,
        };
        if let Some(binding) = binding {
            self.finish_listen(binding);
        }
        true
    }

    pub(crate) fn poll(&mut self) {
        #[cfg(windows)]
        if let Some(listen) = &mut self.listening {
            let mut next = None;
            let action_kind = listen.kind;
            listen.pads.poll(Instant::now(), |event| {
                let actuated = match event.kind {
                    EventKind::GamepadButton { pressed, .. } => pressed,
                    EventKind::GamepadAxis { axis, value, .. } => {
                        value.abs() >= 0.6
                            && (action_kind != ActionKindSetting::Axis2d
                                || matches!(
                                    axis,
                                    GamepadAxis::LeftX
                                        | GamepadAxis::LeftY
                                        | GamepadAxis::RightX
                                        | GamepadAxis::RightY
                                ))
                    }
                    _ => false,
                };
                if next.is_none() && actuated {
                    next = Some(event.kind);
                }
            });
            if let Some(binding) = next.and_then(|kind| listen.pad(kind)) {
                self.finish_listen(binding);
            }
        }
    }

    fn finish_listen(&mut self, binding: Binding) {
        if let Some(listen) = self.listening.take() {
            self.edit(Edit::Binding(listen.index), &binding.to_text());
        }
    }
}

fn valid_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err("Enter a name without control characters".into());
    }
    Ok(())
}

pub(crate) fn next_name(word: &str, has: impl Fn(&str) -> bool) -> String {
    if !has(word) {
        return word.into();
    }
    for i in 2u64.. {
        let name = format!("{word}_{i}");
        if !has(&name) {
            return name;
        }
    }
    unreachable!("a project's names fit in memory")
}

pub(crate) fn read_settings(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn load(path: &Path) -> Result<(InputSettings, AssetId, Option<String>), String> {
    let text = read_settings(path)?;
    let (settings, id) = if let Some(text) = &text {
        let (settings, report) =
            InputSettings::parse(text).map_err(|e| format!("{}: {e}", path.display()))?;
        (settings, report.id.unwrap_or_else(AssetId::new))
    } else {
        (InputSettings::default(), AssetId::new())
    };
    Ok((settings, id, text))
}

struct Listen {
    kind: ActionKindSetting,
    index: Option<usize>,
    modifiers: Vec<Key>,
    buttons: Vec<ButtonSource>,
    #[cfg(windows)]
    pads: engine_input::platform::XInput,
}

impl Listen {
    fn new(kind: ActionKindSetting, index: Option<usize>) -> Self {
        #[cfg(windows)]
        let pads = {
            let mut pads = engine_input::platform::XInput::new();
            // Held buttons and tilted sticks are not new inputs to listen to.
            pads.poll(Instant::now(), |_| {});
            pads
        };
        Self {
            kind,
            index,
            modifiers: Vec::new(),
            buttons: Vec::new(),
            #[cfg(windows)]
            pads,
        }
    }

    fn hint(&self) -> &'static str {
        match (self.kind, self.buttons.len()) {
            (ActionKindSetting::Button, _) => "Press a control. Esc cancels.",
            (ActionKindSetting::Axis1d, 0) => {
                "Move an axis or press the negative control. Esc cancels."
            }
            (ActionKindSetting::Axis1d, _) => "Press the positive control. Esc cancels.",
            (ActionKindSetting::Axis2d, 0) => "Move a stick or press Up. Esc cancels.",
            (ActionKindSetting::Axis2d, 1) => "Press Down. Esc cancels.",
            (ActionKindSetting::Axis2d, 2) => "Press Left. Esc cancels.",
            (ActionKindSetting::Axis2d, _) => "Press Right. Esc cancels.",
        }
    }

    fn key(&mut self, key: Key, pressed: bool) -> Option<Binding> {
        if matches!(
            key,
            Key::ControlLeft
                | Key::ControlRight
                | Key::ShiftLeft
                | Key::ShiftRight
                | Key::AltLeft
                | Key::AltRight
        ) {
            self.modifiers.retain(|&held| held != key);
            if pressed {
                self.modifiers.push(key);
            }
            return None;
        }
        if pressed {
            self.button(key.into())
        } else {
            None
        }
    }

    fn button(&mut self, button: ButtonSource) -> Option<Binding> {
        if self.kind == ActionKindSetting::Button {
            return Some(Binding::chord(&self.modifiers, button));
        }
        if !self.buttons.contains(&button) {
            self.buttons.push(button);
        }
        match (self.kind, self.buttons.as_slice()) {
            (ActionKindSetting::Axis1d, &[negative, positive]) => {
                Some(Binding::Buttons1d { negative, positive })
            }
            (ActionKindSetting::Axis2d, &[up, down, left, right]) => Some(Binding::Buttons2d {
                up,
                down,
                left,
                right,
            }),
            _ => None,
        }
    }

    #[cfg(windows)]
    fn pad(&mut self, kind: EventKind) -> Option<Binding> {
        match kind {
            EventKind::GamepadButton {
                button,
                pressed: true,
                ..
            } => self.button(button.into()),
            EventKind::GamepadAxis { axis, value, .. } if value.abs() >= 0.6 => match self.kind {
                ActionKindSetting::Button => self.button(if value.is_sign_positive() {
                    ButtonSource::AxisPositive(axis)
                } else {
                    ButtonSource::AxisNegative(axis)
                }),
                ActionKindSetting::Axis1d => Some(Binding::Axis {
                    axis,
                    scale: value.signum(),
                }),
                ActionKindSetting::Axis2d => {
                    let stick = match axis {
                        GamepadAxis::LeftX | GamepadAxis::LeftY => Stick::Left,
                        GamepadAxis::RightX | GamepadAxis::RightY => Stick::Right,
                        GamepadAxis::LeftTrigger | GamepadAxis::RightTrigger => return None,
                    };
                    Some(Binding::Stick { stick, scale: 1.0 })
                }
            },
            _ => None,
        }
    }
}
