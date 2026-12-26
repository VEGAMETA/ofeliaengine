//! Zero-allocation-per-frame renderer for the Luau References bottom panel (ADR 0128).

use super::{Align, Direction, Palette, SMALL, ShellResponse, Size, Style, Ui, bar, text};
use crate::references::{RefAction, RefRowKind, ReferencesPanel};
use engine_luau_analysis::ReferenceKind;

pub(super) fn draw(ui: &mut Ui, v: &ReferencesPanel, p: &Palette, out: &mut ShellResponse) {
    engine_profiler::zone!("editor::references_panel");
    let panel = Style {
        size: [Size::Grow(1.0), Size::Fixed(240.0)],
        direction: Direction::Column,
        background: Some(p.dock),
        ..Style::default()
    };
    ui.container("references", panel, |ui| {
        ui.row("references header", bar(p, 28.0), |ui| {
            text(
                ui,
                "title",
                &v.title,
                SMALL,
                if v.busy { p.warning } else { p.text },
            );
            ui.spacer("fill");
            if v.has_rename_preview() {
                let apply_id = ui.container(
                    "apply_rename",
                    Style {
                        padding: [10.0, 3.0, 10.0, 3.0],
                        radius: 3.0,
                        background: Some(p.accent),
                        align_cross: Align::Center,
                        ..Style::default()
                    },
                    |ui| {
                        text(ui, "label", "Apply Rename", SMALL, p.text);
                    },
                );
                if ui.sense(apply_id, false).clicked {
                    out.ref_action = Some(RefAction::ApplyRename);
                }
                let cancel_id = ui.container(
                    "cancel_rename",
                    Style {
                        padding: [8.0, 3.0, 8.0, 3.0],
                        radius: 3.0,
                        background: Some(p.field),
                        align_cross: Align::Center,
                        ..Style::default()
                    },
                    |ui| {
                        text(ui, "label", "Cancel", SMALL, p.text);
                    },
                );
                if ui.sense(cancel_id, false).clicked {
                    out.ref_action = Some(RefAction::CancelRename);
                }
            } else {
                let close_id = ui.container(
                    "close",
                    Style {
                        padding: [8.0, 3.0, 8.0, 3.0],
                        radius: 3.0,
                        background: Some(p.field),
                        align_cross: Align::Center,
                        ..Style::default()
                    },
                    |ui| {
                        text(ui, "label", "Close", SMALL, p.text);
                    },
                );
                if ui.sense(close_id, false).clicked {
                    out.ref_action = Some(RefAction::Close);
                }
            }
        });
        if !v.warning.is_empty() {
            ui.row(
                "references warning",
                Style {
                    size: [Size::Grow(1.0), Size::Fixed(20.0)],
                    padding: [8.0, 0.0, 8.0, 0.0],
                    align_cross: Align::Center,
                    background: Some(p.header),
                    ..Style::default()
                },
                |ui| {
                    text(ui, "warn", &v.warning, SMALL, p.warning);
                },
            );
        }
        ui.scroll_column("references rows", |ui| {
            for &row_idx in &v.visible {
                let row = &v.rows[row_idx];
                ui.push_id(row_idx as u64);
                let selected = v.selected == Some(row_idx);
                match row.kind {
                    RefRowKind::Group {
                        group,
                        open,
                        dynamic,
                    } => {
                        let id = ui.container(
                            "group",
                            Style {
                                size: [Size::Grow(1.0), Size::Fixed(22.0)],
                                padding: [8.0, 0.0, 8.0, 0.0],
                                gap: 6.0,
                                align_cross: Align::Center,
                                background: Some(p.header),
                                ..Style::default()
                            },
                            |ui| {
                                text(
                                    ui,
                                    "disclosure",
                                    if open { "▾" } else { "▸" },
                                    SMALL,
                                    if dynamic { p.warning } else { p.accent },
                                );
                                text(
                                    ui,
                                    "name",
                                    &row.text,
                                    SMALL,
                                    if dynamic { p.warning } else { p.text },
                                );
                            },
                        );
                        if ui.sense(id, false).clicked {
                            out.ref_action = Some(RefAction::ToggleGroup(group));
                        }
                    }
                    RefRowKind::Match { kind, .. } => {
                        let hovered = ui.is_hovered(ui.id("match"));
                        let bg = if selected {
                            Some(p.selection_dim)
                        } else if hovered {
                            Some(p.field_hover)
                        } else {
                            None
                        };
                        let badge_color = match kind {
                            ReferenceKind::Definition => p.accent,
                            ReferenceKind::Write => p.warning,
                            ReferenceKind::PotentialDynamic => p.warning,
                            ReferenceKind::Read | ReferenceKind::Type => p.text_dim,
                        };
                        let id = ui.container(
                            "match",
                            Style {
                                size: [Size::Grow(1.0), Size::Fixed(20.0)],
                                padding: [22.0, 0.0, 8.0, 0.0],
                                gap: 8.0,
                                align_cross: Align::Center,
                                background: bg,
                                ..Style::default()
                            },
                            |ui| {
                                text(ui, "loc", &row.loc, SMALL, p.text_dim);
                                text(ui, "badge", row.badge, SMALL, badge_color);
                                text(ui, "preview", &row.text, SMALL, p.text);
                            },
                        );
                        if ui.sense(id, false).clicked {
                            out.ref_action = Some(RefAction::Jump(row_idx));
                        }
                    }
                }
                ui.pop_id();
            }
        });
    });
}
