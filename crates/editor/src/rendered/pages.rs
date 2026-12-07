use gpui::{AnyElement, ClickEvent, Context, SharedString, div, prelude::*};
use model::latex::Progress;
use model::typeset::{Diagnostic, Origin, SourceFile, Warning, WarningKind};
use state::render::pages::{Drawn, Status, status};
use state::view::layout::PaneId;

use super::update;
use crate::fonts::hsla;
use crate::workspace::Workspace;

pub fn header(
    workspace: &Workspace,
    pane: PaneId,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let (state, theme, fonts) = (&workspace.state, &workspace.theme, &workspace.fonts);
    let strip = |color: gpui::Hsla| {
        div()
            .flex_none()
            .w_full()
            .px_3()
            .py_1()
            .font(fonts.ui.clone())
            .text_size(fonts.ui_size)
            .text_color(color)
            .bg(color.opacity(0.12))
            .border_t_1()
            .border_color(hsla(theme.chrome.border))
    };
    // Clicking a diagnostic strip opens the first entry's place.
    let diagnostics = |first: &Diagnostic,
                       errors: &[Diagnostic],
                       warnings: &[Warning],
                       mark: &str,
                       color: gpui::Hsla| {
        let place = match &first.origin {
            Origin::Span {
                file: SourceFile::Project(path),
                start,
                ..
            } => format!(
                "{}:{}:{}: ",
                state.project.root.label(path),
                start.line + 1,
                start.column + 1
            ),
            Origin::Span {
                file:
                    file @ (SourceFile::Embedded(_) | SourceFile::Package(_) | SourceFile::TexTree(_)),
                start,
                ..
            } => format!("{file}:{}:{}: ", start.line + 1, start.column + 1),
            Origin::Detached => String::new(),
        };
        let layout = (warnings.iter())
            .filter(|warning| warning.kind == WarningKind::Layout)
            .count();
        let counts = [
            (errors.len(), "error", "errors"),
            (warnings.len() - layout, "warning", "warnings"),
            (layout, "layout", "layout"),
        ];
        let more = match errors.len() + warnings.len() {
            1 => String::new(),
            _ => {
                let parts: Vec<String> = (counts.iter())
                    .filter(|(count, _, _)| *count > 0)
                    .map(|(count, one, many)| match count {
                        1 => format!("1 {one}"),
                        _ => format!("{count} {many}"),
                    })
                    .collect();
                format!("   {}", parts.join(" · "))
            }
        };
        let workspace = cx.weak_entity();
        strip(color)
            .id("pages-diagnostics")
            .cursor_pointer()
            .on_click(move |_: &ClickEvent, window, cx| {
                cx.stop_propagation();
                update(&workspace, window, cx, |this| {
                    state::render::pages::goto_diagnostic(&mut this.state, pane, &mut this.effects)
                });
            })
            .child(SharedString::from(format!(
                "{mark} {place}{}{more}",
                first.message
            )))
            .into_any_element()
    };
    let note = |text: String| {
        strip(hsla(theme.muted))
            .child(SharedString::from(text))
            .into_any_element()
    };
    match status(state, pane)? {
        Status::Pages {
            errors: errors @ [first, ..],
            warnings,
            ..
        } => Some(diagnostics(
            first,
            errors,
            warnings,
            "✘",
            hsla(theme.prose.error),
        )),
        Status::Pages {
            errors: [],
            warnings:
                warnings @ [
                    Warning {
                        kind: WarningKind::References | WarningKind::General,
                        diagnostic: first,
                    },
                    ..,
                ],
            ..
        } => Some(diagnostics(
            first,
            &[],
            warnings,
            "⚠",
            hsla(theme.prose.warning),
        )),
        Status::Pages {
            errors: [],
            warnings:
                []
                | [
                    Warning {
                        kind: WarningKind::Layout,
                        ..
                    },
                    ..,
                ],
            drawn: Drawn::Waiting,
            ..
        } => Some(note("compiling…".into())),
        Status::Pages {
            errors: [],
            warnings:
                []
                | [
                    Warning {
                        kind: WarningKind::Layout,
                        ..
                    },
                    ..,
                ],
            drawn: Drawn::Yes | Drawn::No,
            ..
        } => None,
        Status::NoMain => Some(note(
            "this file has no \\documentclass, and no document in the project inputs it".into(),
        )),
        Status::Finding => Some(note(
            "looking for the document this file belongs to…".into(),
        )),
        Status::Ambiguous(mains) => {
            let root = state.project.root.path();
            let names: Vec<String> = (mains.iter())
                .map(|main| {
                    main.strip_prefix(root)
                        .unwrap_or(main)
                        .display()
                        .to_string()
                })
                .collect();
            Some(note(format!(
                "this file is part of {}; add \"% !TEX root = …\" to choose one",
                names.join(" and ")
            )))
        }
        Status::Unusable(bad) => Some(note(bad.to_string())),
        Status::Installing(progress) => Some(note(match progress {
            Progress::Catalogue => "TeX Live: reading the package list…".into(),
            Progress::Fetching { done, total } => {
                format!(
                    "TeX Live: downloading {} of {} MB",
                    done / 1_000_000,
                    total / 1_000_000
                )
            }
            Progress::Unpacking { done, total } => {
                format!("TeX Live: unpacking {done} of {total} packages")
            }
            Progress::Indexing => "TeX Live: indexing files…".into(),
            Progress::Format(engine) => {
                format!("TeX Live: building the {} format…", engine.format())
            }
        })),
    }
}
