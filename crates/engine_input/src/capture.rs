//! Collecting a physical binding for a game or an editor rebinding screen (ADR 0127).

use crate::{ActionKind, Binding, ButtonSource, GamepadAxis, Modifiers, Stick};

/// Stick drift and minor adjustments of a held axis are ignored during capture.
pub(crate) const AXIS_THRESHOLD: f32 = 0.6;

pub(crate) struct Capture {
    kind: ActionKind,
    buttons: [Option<ButtonSource>; 4],
    pub(crate) binding: Option<Binding>,
}

impl Capture {
    pub(crate) fn new(kind: ActionKind) -> Self {
        Self {
            kind,
            buttons: [None; 4],
            binding: None,
        }
    }

    pub(crate) fn button(&mut self, source: ButtonSource, modifiers: Modifiers) {
        if self.kind == ActionKind::Button {
            self.binding = Some(Binding::Button { source, modifiers });
            return;
        }
        if self.buttons.contains(&Some(source)) {
            return;
        }
        if let Some(next) = self.buttons.iter_mut().find(|button| button.is_none()) {
            *next = Some(source);
        }
        self.binding = match (self.kind, self.buttons) {
            (ActionKind::Axis1d, [Some(negative), Some(positive), _, _]) => {
                Some(Binding::Buttons1d { negative, positive })
            }
            (ActionKind::Axis2d, [Some(up), Some(down), Some(left), Some(right)]) => {
                Some(Binding::Buttons2d {
                    up,
                    down,
                    left,
                    right,
                })
            }
            _ => None,
        };
    }

    pub(crate) fn axis(&mut self, axis: GamepadAxis, value: f32, modifiers: Modifiers) {
        self.binding = match self.kind {
            ActionKind::Button => Some(Binding::Button {
                source: if value.is_sign_positive() {
                    ButtonSource::AxisPositive(axis)
                } else {
                    ButtonSource::AxisNegative(axis)
                },
                modifiers,
            }),
            ActionKind::Axis1d => Some(Binding::Axis {
                axis,
                scale: value.signum(),
            }),
            ActionKind::Axis2d => {
                let stick = match axis {
                    GamepadAxis::LeftX | GamepadAxis::LeftY => Stick::Left,
                    GamepadAxis::RightX | GamepadAxis::RightY => Stick::Right,
                    GamepadAxis::LeftTrigger | GamepadAxis::RightTrigger => return,
                };
                Some(Binding::Stick { stick, scale: 1.0 })
            }
        };
    }
}
