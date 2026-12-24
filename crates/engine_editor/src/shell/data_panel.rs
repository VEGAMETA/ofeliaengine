//! Bounded layout shared by the save inspector and localization table.
use super::{
    Align, Color, Direction, Palette, SMALL, ShellResponse, Size, Style, Ui, field_look, used,
};
use crate::data::{Action, PAGE, Panel};

fn line(h: f32) -> Style {
    Style {
        size: [Size::Grow(1.0), Size::Fixed(h)],
        align_cross: Align::Center,
        gap: 5.0,
        clip: true,
        ..Style::default()
    }
}

fn cell(ui: &mut Ui, key: &str, s: &str, width: f32, color: Color) {
    ui.container(
        key,
        Style {
            size: [Size::Grow(width), Size::Fixed(18.)],
            clip: true,
            align_cross: Align::Center,
            ..Style::default()
        },
        |ui| {
            super::text(ui, "text", s, SMALL, color);
        },
    );
}

fn button(ui: &mut Ui, key: &str, label: &str, p: &Palette) -> bool {
    let id = ui.id(key);
    let focus = ui.is_hovered(id);
    let b = ui.container(
        key,
        Style {
            size: [Size::Fit, Size::Fixed(21.)],
            padding: [7., 0., 7., 0.],
            radius: 3.,
            background: Some(if focus { p.field_hover } else { p.field }),
            align_cross: Align::Center,
            ..Style::default()
        },
        |ui| {
            super::text(ui, "label", label, SMALL, p.text);
        },
    );
    ui.sense(b, true).clicked
}

fn columns(ui: &mut Ui, values: [&str; 3], color: Color) {
    for ((key, width), value) in [("path", 1.3), ("before", 1.), ("after", 1.)]
        .into_iter()
        .zip(values)
    {
        cell(ui, key, value, width, color);
    }
}

pub(super) fn draw(ui: &mut Ui, v: &Panel, p: &Palette, out: &mut ShellResponse) {
    engine_profiler::zone!("editor::data_panel");
    ui.container(
        "data tools",
        Style {
            direction: Direction::Column,
            size: [
                Size::Grow(1.),
                Size::Fixed(if v.draft.is_some() { 342. } else { 312. }),
            ],
            padding: [8., 5., 8., 5.],
            gap: 3.,
            background: Some(p.dock),
            clip: true,
            ..Style::default()
        },
        |ui| {
            ui.row("tools", line(24.), |ui| {
                for (i, key) in v.buttons.iter().enumerate() {
                    if button(ui, key, key, p) {
                        out.data_action = Some(Action::Button(i));
                    }
                }
                if v.live {
                    return;
                }
                if v.busy {
                    super::text(ui, "busy", "Working…", SMALL, p.warning);
                }
                let style = Style {
                    background: Some(p.field),
                    padding: [6., 0., 6., 0.],
                    ..line(22.)
                };
                let look = field_look(p, style, "Filter keys, paths and values", false);
                out.data_search = used(ui.text_field("search", &v.query, &look));
            });
            ui.row("title", line(20.), |ui| {
                cell(ui, "title", &v.title, 1., p.text)
            });
            ui.row(
                "tables",
                Style {
                    size: [Size::Grow(1.), Size::Grow(1.)],
                    gap: 12.,
                    clip: true,
                    ..Style::default()
                },
                |ui| {
                    let column = Style {
                        direction: Direction::Column,
                        size: [Size::Grow(1.), Size::Grow(1.)],
                        clip: true,
                        ..Style::default()
                    };
                    ui.container(
                        "sources",
                        Style {
                            size: [Size::Fixed(196.), Size::Grow(1.)],
                            ..column
                        },
                        |ui| {
                            ui.row("page", line(24.), |ui| {
                                if v.live {
                                    cell(ui, "name", "Link preset", 1., p.text_dim);
                                    return;
                                }
                                if button(ui, "prev", "<", p) {
                                    out.data_action = Some(Action::Sources(false));
                                }
                                cell(ui, "name", "Sources", 1., p.text_dim);
                                if button(ui, "next", ">", p) {
                                    out.data_action = Some(Action::Sources(true));
                                }
                            });
                            for (i, name) in
                                v.sources.iter().enumerate().skip(v.first_source).take(PAGE)
                            {
                                ui.push_id(i as u64);
                                let selected = v.source == Some(i);
                                let bg = if selected {
                                    Some(p.selection_dim)
                                } else {
                                    ui.is_hovered(ui.id("source")).then_some(p.field_hover)
                                };
                                let id = ui.container(
                                    "source",
                                    Style {
                                        background: bg,
                                        ..line(20.)
                                    },
                                    |ui| {
                                        cell(
                                            ui,
                                            "name",
                                            name,
                                            1.,
                                            if selected { p.accent } else { p.text },
                                        )
                                    },
                                );
                                if ui.sense(id, true).clicked {
                                    out.data_action = Some(Action::Source(i));
                                }
                                ui.pop_id();
                            }
                        },
                    );
                    ui.container("rows", column, |ui| {
                        ui.row("page", line(24.), |ui| {
                            columns(ui, v.heading, p.text_dim);
                            if v.live {
                                return;
                            }
                            if button(ui, "prev", "<", p) {
                                out.data_action = Some(Action::Page(false));
                            }
                            super::text(ui, "count", &v.count, SMALL, p.text_dim);
                            if button(ui, "next", ">", p) {
                                out.data_action = Some(Action::Page(true));
                            }
                        });
                        for &i in v.visible.iter().skip(v.first).take(PAGE) {
                            let row = &v.rows[i];
                            ui.push_id(i as u64);
                            let bg = if v.selected == Some(i) {
                                Some(p.selection_dim)
                            } else {
                                ui.is_hovered(ui.id("row")).then_some(p.field_hover)
                            };
                            let id = ui.container(
                                "row",
                                Style {
                                    background: bg,
                                    ..line(20.)
                                },
                                |ui| {
                                    if let Some((_, open)) = row.branch
                                        && v.query.is_empty()
                                    {
                                        super::text(
                                            ui,
                                            "disclosure",
                                            if open { "−" } else { "+" },
                                            SMALL,
                                            p.accent,
                                        );
                                    }
                                    columns(
                                        ui,
                                        row.cells.each_ref().map(String::as_str),
                                        if row.warning { p.warning } else { p.text },
                                    );
                                },
                            );
                            if ui.sense(id, true).clicked {
                                out.data_action = Some(Action::Row(i));
                            }
                            ui.pop_id();
                        }
                    });
                },
            );
            if let Some(value) = &v.draft
                && !v.busy
            {
                ui.push_id(v.revision);
                let style = Style {
                    background: Some(p.field),
                    padding: [6., 0., 6., 0.],
                    ..line(24.)
                };
                out.data_edit = used(ui.text_field(
                    "translation",
                    value,
                    &field_look(p, style, "Translation", false),
                ));
                ui.pop_id();
            }
            ui.row("details", line(20.), |ui| {
                cell(
                    ui,
                    "note",
                    &v.note,
                    1.,
                    if v.error { p.warning } else { p.text_dim },
                )
            });
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paint::UiText;
    use engine_ui::{DrawCmd, Theme, UiInput};

    #[test]
    fn translation_tab_layout_and_keyboard_sized_pages() -> Result<(), String> {
        let mut ui = Ui::new(Theme::default());
        let mut text = UiText::new().map_err(|e| e.to_string())?;
        let p = Palette::default();
        let mut view = crate::data::Localization::default();
        view.configure(std::path::Path::new("."), None);
        let v = &mut view.panel;
        v.sources = vec!["en".into(), "ru".into()];
        v.draft = Some("Играть".into());
        v.replace(
            (0..40)
                .map(|i| crate::data::Row::new(format!("play-{i}"), "Play", "Играть", false))
                .collect(),
        );
        let mut frame = |mouse: Option<[f32; 2]>, press: bool, release: bool| {
            ui.begin_frame(
                &UiInput {
                    mouse,
                    mouse_down: press,
                    mouse_pressed: press,
                    mouse_released: release,
                    ..UiInput::default()
                },
                [1280., 720.],
            );
            let mut out = ShellResponse::default();
            draw(&mut ui, v, &p, &mut out);
            let f = ui.end_frame(&mut text);
            let pos = f.commands.iter().find_map(|cmd| match cmd {
                DrawCmd::Text { rect, range, .. } if &f.text[range.clone()] == "play-9" => {
                    Some([rect.pos[0] + 3., rect.pos[1] + 4.])
                }
                _ => None,
            });
            assert!(!f.text.contains("play-10"));
            (out.data_action, pos)
        };
        let pos = frame(None, false, false)
            .1
            .ok_or("last visible row was clipped")?;
        assert!(pos[1] < 342.);
        frame(Some(pos), false, false);
        frame(Some(pos), true, false);
        assert_eq!(frame(Some(pos), false, true).0, Some(Action::Row(9)));
        Ok(())
    }
}
