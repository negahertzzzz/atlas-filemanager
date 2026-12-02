//! "Organize folder": the rules of one folder, a rule editor, a preview of
//! every step, and Apply. Moves go through the transfer engine (conflicts are
//! renamed, Ctrl+Z undoes them); deletions go to the Recycle Bin.

use crate::app::App;
use crate::ui::icons::{icon, AtlasIcon};
use atlas_core::fs::organize::{self, Plan, Rule, RuleAction, RuleProblem, StepAction};
use atlas_model::app_state::BgResult;
use gpui::prelude::*;
use gpui::ColorExt as _;
use gpui::{div, px, AnyElement, Context, Entity, KeyDownEvent, MouseButton, SharedString, Window};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::InputState;
use gpui_component::scroll::ScrollableElement;
use gpui_component::{h_flex, v_flex, ActiveTheme, Disableable};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const PREVIEW_ROWS: usize = 300;

pub(crate) struct OrganizeState {
    folder: PathBuf,
    rules: Vec<Rule>,
    /// The rule being edited (`None` index = a new one) and its form fields:
    /// name, extensions, name pattern, days, MB, destination.
    editor: Option<(Option<usize>, Rule)>,
    inputs: Vec<Entity<InputState>>,
    /// The preview, filled by a worker; `None` inside = still computing.
    plan: Option<Arc<Mutex<Option<Result<Plan, String>>>>>,
    error: Option<String>,
}

fn problem_text(problem: RuleProblem) -> String {
    match problem {
        RuleProblem::NoName => rust_i18n::t!("organize_err_name"),
        RuleProblem::NoDestination => rust_i18n::t!("organize_err_destination"),
        RuleProblem::BadTemplate => rust_i18n::t!("organize_err_template"),
        RuleProblem::RecycleNeedsCondition => rust_i18n::t!("organize_err_recycle"),
    }
    .into_owned()
}

/// "jpg, png · IMG_* · > 30 d · > 10 MB → Pictures\{year}"
fn summary(rule: &Rule) -> String {
    let mut parts = Vec::new();
    let exts = organize::parse_extensions(&rule.extensions);
    if !exts.is_empty() {
        parts.push(exts.join(", "));
    }
    if !rule.name_matches.trim().is_empty() {
        parts.push(format!("\u{201c}{}\u{201d}", rule.name_matches.trim()));
    }
    if let Some(days) = rule.older_than_days {
        parts.push(rust_i18n::t!("organize_sum_days", days = days).into_owned());
    }
    if let Some(mb) = rule.larger_than_mb {
        parts.push(format!("> {mb} MB"));
    }
    if parts.is_empty() {
        parts.push(rust_i18n::t!("organize_sum_all").into_owned());
    }
    let action = match &rule.action {
        RuleAction::MoveTo(dir) => dir.clone(),
        RuleAction::Rename(template) => {
            rust_i18n::t!("organize_sum_rename", template = template).into_owned()
        }
        RuleAction::Recycle => rust_i18n::t!("organize_action_recycle").into_owned(),
    };
    format!("{} \u{2192} {action}", parts.join(" \u{b7} "))
}

impl App {
    pub(crate) fn open_organize(&mut self, folder: PathBuf) {
        let rules = organize::load(&folder);
        self.organize = Some(OrganizeState {
            folder,
            rules,
            editor: None,
            inputs: Vec::new(),
            plan: None,
            error: None,
        });
    }

    fn organize_save_rules(&mut self) {
        let Some(state) = self.organize.as_mut() else {
            return;
        };
        state.plan = None;
        if let Err(e) = organize::save(&state.folder, &state.rules) {
            state.error = Some(rust_i18n::t!("organize_err_save", detail = e).into_owned());
        }
    }

    fn organize_edit(&mut self, index: Option<usize>) {
        if let Some(state) = self.organize.as_mut() {
            let rule = index
                .and_then(|i| state.rules.get(i).cloned())
                .unwrap_or_default();
            state.editor = Some((index, rule));
            state.inputs.clear();
            state.error = None;
        }
    }

    fn organize_commit_editor(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.organize.as_mut() else {
            return;
        };
        let Some((index, mut rule)) = state.editor.clone() else {
            return;
        };
        let values: Vec<String> = state
            .inputs
            .iter()
            .map(|i| i.read(cx).value().trim().to_string())
            .collect();
        let [name, exts, pattern, days, mb, target] = values.as_slice() else {
            return;
        };
        let number = |text: &str| -> Result<Option<u64>, ()> {
            if text.is_empty() {
                Ok(None)
            } else {
                text.parse().map(Some).map_err(|_| ())
            }
        };
        let (Ok(days), Ok(mb)) = (number(days), number(mb)) else {
            state.error = Some(rust_i18n::t!("organize_err_number").into_owned());
            return;
        };
        rule.name = name.clone();
        rule.extensions = exts.clone();
        rule.name_matches = pattern.clone();
        rule.older_than_days = days.map(|d| d.min(u64::from(u32::MAX)) as u32);
        rule.larger_than_mb = mb;
        rule.action = match rule.action {
            RuleAction::MoveTo(_) => RuleAction::MoveTo(target.clone()),
            RuleAction::Rename(_) => RuleAction::Rename(target.clone()),
            RuleAction::Recycle => RuleAction::Recycle,
        };
        if let Err(problem) = rule.validate() {
            state.error = Some(problem_text(problem));
            return;
        }
        match index.filter(|&i| i < state.rules.len()) {
            Some(i) => state.rules[i] = rule,
            None => state.rules.push(rule),
        }
        state.editor = None;
        state.inputs.clear();
        state.error = None;
        self.organize_save_rules();
    }

    fn organize_preview(&mut self) {
        let Some(state) = self.organize.as_mut() else {
            return;
        };
        let slot: Arc<Mutex<Option<Result<Plan, String>>>> = Arc::default();
        state.plan = Some(slot.clone());
        state.error = None;
        let (folder, rules, tx) = (state.folder.clone(), state.rules.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let result = organize::facts(&folder)
                .map(|facts| {
                    organize::plan(
                        &folder,
                        &rules,
                        &facts,
                        &|p| std::fs::symlink_metadata(p).is_ok(),
                        std::time::SystemTime::now(),
                    )
                })
                .map_err(|e| e.to_string());
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            let _ = tx.send(BgResult::OverlayWake);
        });
    }

    fn organize_apply(&mut self) {
        let Some(state) = self.organize.as_ref() else {
            return;
        };
        let plan = state
            .plan
            .as_ref()
            .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone());
        let Some(Ok(plan)) = plan else {
            return;
        };
        let mut moves = Vec::new();
        let mut recycle = Vec::new();
        for step in plan.steps {
            match step.action {
                StepAction::Move(dest) => moves.push((step.source, dest)),
                StepAction::Recycle => recycle.push(step.source),
            }
        }
        // reason: the user clicked Apply; a few folders, created right before the move.
        #[allow(clippy::disallowed_methods)]
        for parent in moves.iter().filter_map(|(_, dest)| dest.parent()) {
            if let Err(e) = std::fs::create_dir_all(parent) {
                let detail = format!("{}: {e}", parent.display());
                if let Some(state) = self.organize.as_mut() {
                    state.error =
                        Some(rust_i18n::t!("organize_err_apply", detail = detail).into_owned());
                }
                return;
            }
        }
        let count = moves.len() + recycle.len();
        let pairs = moves
            .into_iter()
            .map(|(src, dst)| atlas_core::fs::transfer::TransferPair {
                src,
                dst,
                on_conflict: atlas_model::ops::Resolution::Rename,
            })
            .collect();
        self.spawn_transfer(
            pairs,
            atlas_model::ops::TransferKind::Move,
            atlas_model::ops::TransferOrigin::Menu,
        );
        if !recycle.is_empty() {
            self.delete_files(recycle, true);
        }
        self.organize = None;
        self.toast_info(rust_i18n::t!("organize_applied", count = count).into_owned());
    }

    fn ensure_organize_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.organize.as_ref() else {
            return;
        };
        let Some((_, rule)) = state.editor.as_ref() else {
            return;
        };
        if !state.inputs.is_empty() {
            return;
        }
        let target = match &rule.action {
            RuleAction::MoveTo(s) | RuleAction::Rename(s) => s.clone(),
            RuleAction::Recycle => String::new(),
        };
        let fields = [
            (rust_i18n::t!("organize_ph_name"), rule.name.clone()),
            (rust_i18n::t!("organize_ph_exts"), rule.extensions.clone()),
            (
                rust_i18n::t!("organize_ph_pattern"),
                rule.name_matches.clone(),
            ),
            (
                "30".into(),
                rule.older_than_days
                    .map(|d| d.to_string())
                    .unwrap_or_default(),
            ),
            (
                "100".into(),
                rule.larger_than_mb
                    .map(|d| d.to_string())
                    .unwrap_or_default(),
            ),
            (rust_i18n::t!("organize_ph_target"), target),
        ];
        let inputs = fields
            .into_iter()
            .map(|(ph, value)| {
                crate::ui::text_input::single_line(window, cx, ph.to_string(), value)
            })
            .collect();
        if let Some(state) = self.organize.as_mut() {
            state.inputs = inputs;
        }
    }

    pub(crate) fn render_organize(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_organize_inputs(window, cx);
        let focus = self.overlay_focus(cx);
        let Some(state) = self.organize.as_ref() else {
            return div().into_any_element();
        };
        let (popover, fg, muted, border, accent, danger) = {
            let t = cx.theme();
            (
                t.popover,
                t.popover_foreground,
                t.muted_foreground,
                t.border,
                t.primary,
                t.danger,
            )
        };
        let view = cx.entity();
        let scroll = window
            .use_keyed_state("organize-scroll", cx, |_, _| gpui::ScrollHandle::new())
            .read(cx)
            .clone();
        let body_height = (window.viewport_size().height - px(220.)).max(px(120.));

        let mut body = v_flex().gap_3();
        let editing = state.editor.is_some();
        if let Some((_, rule)) = &state.editor {
            let field = |label: SharedString, input: &Entity<InputState>| {
                v_flex()
                    .gap_1()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_xs().text_color(muted).child(label))
                    .child(crate::ui::text_input::bordered(input))
            };
            if let [name, exts, pattern, days, mb, target] = state.inputs.as_slice() {
                let kind = std::mem::discriminant(&rule.action);
                let pill = |id: &'static str, label: SharedString, action: RuleAction| {
                    let selected = std::mem::discriminant(&action) == kind;
                    let pill_view = view.clone();
                    div()
                        .id(id)
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(if selected { accent } else { border })
                        .when(selected, |d| d.bg(accent.opacity(0.15)))
                        .cursor_pointer()
                        .text_xs()
                        .hover(move |h| h.bg(border.opacity(0.5)))
                        .child(label)
                        .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                            pill_view.update(cx, |this, cx| {
                                if let Some((_, rule)) =
                                    this.organize.as_mut().and_then(|s| s.editor.as_mut())
                                {
                                    rule.action = action.clone();
                                }
                                cx.notify();
                            });
                        })
                };
                let recycle = matches!(rule.action, RuleAction::Recycle);
                body = body
                    .child(field(
                        rust_i18n::t!("organize_field_name").into_owned().into(),
                        name,
                    ))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(rust_i18n::t!("organize_conditions").to_string()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(field(
                                rust_i18n::t!("organize_field_exts").into_owned().into(),
                                exts,
                            ))
                            .child(field(
                                rust_i18n::t!("organize_field_pattern").into_owned().into(),
                                pattern,
                            )),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(field(
                                rust_i18n::t!("organize_field_days").into_owned().into(),
                                days,
                            ))
                            .child(field(
                                rust_i18n::t!("organize_field_mb").into_owned().into(),
                                mb,
                            )),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(rust_i18n::t!("organize_action").to_string()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(pill(
                                "organize-act-move",
                                rust_i18n::t!("organize_action_move").into_owned().into(),
                                RuleAction::MoveTo(String::new()),
                            ))
                            .child(pill(
                                "organize-act-rename",
                                rust_i18n::t!("organize_action_rename").into_owned().into(),
                                RuleAction::Rename(String::new()),
                            ))
                            .child(pill(
                                "organize-act-recycle",
                                rust_i18n::t!("organize_action_recycle").into_owned().into(),
                                RuleAction::Recycle,
                            )),
                    )
                    .when(!recycle, |b| {
                        b.child(field(
                            rust_i18n::t!("organize_field_target").into_owned().into(),
                            target,
                        ))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(rust_i18n::t!("organize_vars").to_string()),
                        )
                    });
            }
        } else {
            if state.rules.is_empty() {
                body = body.child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child(rust_i18n::t!("organize_no_rules").to_string()),
                );
            }
            for (index, rule) in state.rules.iter().enumerate() {
                let toggle_view = view.clone();
                let edit_view = view.clone();
                let delete_view = view.clone();
                let valid = rule.validate().is_ok();
                body = body.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .px_2()
                        .py_1()
                        .rounded(px(crate::ui::RADIUS))
                        .border_1()
                        .border_color(border)
                        .child(
                            div()
                                .id(("organize-toggle", index))
                                .cursor_pointer()
                                .child(icon(
                                    if rule.enabled {
                                        AtlasIcon::Check
                                    } else {
                                        AtlasIcon::Square
                                    },
                                    14.,
                                    if rule.enabled { accent } else { muted },
                                ))
                                .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                                    toggle_view.update(cx, |this, cx| {
                                        if let Some(rule) = this
                                            .organize
                                            .as_mut()
                                            .and_then(|s| s.rules.get_mut(index))
                                        {
                                            rule.enabled = !rule.enabled;
                                        }
                                        this.organize_save_rules();
                                        cx.notify();
                                    });
                                }),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().text_sm().truncate().child(rule.name.clone()))
                                .child(
                                    div()
                                        .text_xs()
                                        .truncate()
                                        .text_color(if valid { muted } else { danger })
                                        .child(summary(rule)),
                                ),
                        )
                        .child(
                            div()
                                .id(("organize-edit", index))
                                .cursor_pointer()
                                .child(icon(AtlasIcon::PencilSimple, 14., muted))
                                .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                                    edit_view.update(cx, |this, cx| {
                                        this.organize_edit(Some(index));
                                        cx.notify();
                                    });
                                }),
                        )
                        .child(
                            div()
                                .id(("organize-delete", index))
                                .cursor_pointer()
                                .child(icon(AtlasIcon::Trash, 14., muted))
                                .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                                    delete_view.update(cx, |this, cx| {
                                        if let Some(state) = this.organize.as_mut() {
                                            if index < state.rules.len() {
                                                state.rules.remove(index);
                                            }
                                        }
                                        this.organize_save_rules();
                                        cx.notify();
                                    });
                                }),
                        ),
                );
            }
            let plan = state
                .plan
                .as_ref()
                .map(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone());
            match plan {
                Some(None) => {
                    body = body.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(rust_i18n::t!("organize_computing").to_string()),
                    );
                }
                Some(Some(Err(error))) => {
                    body = body.child(div().text_xs().text_color(danger).child(error));
                }
                Some(Some(Ok(plan))) => {
                    body = body
                        .child(div().h(px(1.)).w_full().bg(muted.opacity(0.2)))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(
                                    rust_i18n::t!(
                                        "organize_preview_count",
                                        count = plan.steps.len(),
                                        skipped = plan.skipped.len()
                                    )
                                    .to_string(),
                                ),
                        );
                    for step in plan.steps.iter().take(PREVIEW_ROWS) {
                        let from = step
                            .source
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        let to = match &step.action {
                            StepAction::Move(dest) => dest
                                .strip_prefix(&state.folder)
                                .unwrap_or(dest)
                                .display()
                                .to_string(),
                            StepAction::Recycle => {
                                rust_i18n::t!("organize_action_recycle").into_owned()
                            }
                        };
                        body = body.child(
                            h_flex()
                                .gap_2()
                                .text_xs()
                                .child(div().flex_1().min_w_0().truncate().child(from))
                                .child(div().text_color(muted).child("\u{2192}"))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(muted)
                                        .child(to),
                                ),
                        );
                    }
                    if plan.steps.len() > PREVIEW_ROWS {
                        body = body.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(format!("+{}", plan.steps.len() - PREVIEW_ROWS)),
                        );
                    }
                }
                None => {}
            }
        }
        if let Some(error) = &state.error {
            body = body.child(div().text_xs().text_color(danger).child(error.clone()));
        }

        let steps = state
            .plan
            .as_ref()
            .and_then(|slot| {
                slot.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .and_then(|r| r.as_ref().ok().map(|p| p.steps.len()))
            })
            .unwrap_or(0);
        let has_rules = !state.rules.is_empty();
        let folder_label = state.folder.display().to_string();
        let close_view = view.clone();

        let footer = if editing {
            h_flex()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("organize-editor-cancel")
                        .label(rust_i18n::t!("checksum_cancel").to_string())
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(state) = this.organize.as_mut() {
                                state.editor = None;
                                state.inputs.clear();
                                state.error = None;
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("organize-editor-save")
                        .primary()
                        .label(rust_i18n::t!("organize_save").to_string())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.organize_commit_editor(cx);
                            cx.notify();
                        })),
                )
        } else {
            h_flex()
                .justify_between()
                .gap_2()
                .child(
                    Button::new("organize-new")
                        .label(rust_i18n::t!("organize_new_rule").to_string())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.organize_edit(None);
                            cx.notify();
                        })),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("organize-preview")
                                .label(rust_i18n::t!("organize_preview").to_string())
                                .disabled(!has_rules)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.organize_preview();
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("organize-apply")
                                .primary()
                                .label(rust_i18n::t!("organize_apply", count = steps).to_string())
                                .disabled(steps == 0)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.organize_apply();
                                    cx.notify();
                                })),
                        ),
                )
        };

        let panel = v_flex()
            .w(px(640.))
            .max_w(window.viewport_size().width - px(32.))
            .max_h(window.viewport_size().height - px(48.))
            .bg(popover)
            .text_color(fg)
            .border_1()
            .border_color(border)
            .rounded_lg()
            .shadow_lg()
            .occlude()
            .p_4()
            .gap_3()
            .track_focus(&focus)
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _w, cx| {
                if ev.keystroke.key == "escape" {
                    let in_editor = this.organize.as_ref().is_some_and(|s| s.editor.is_some());
                    if let Some(state) = this.organize.as_mut().filter(|_| in_editor) {
                        state.editor = None;
                        state.inputs.clear();
                    } else {
                        this.organize = None;
                    }
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(rust_i18n::t!("organize_title").to_string()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .truncate()
                                    .child(folder_label),
                            ),
                    )
                    .child(
                        div()
                            .id("organize-close")
                            .size(px(22.))
                            .rounded(px(crate::ui::RADIUS))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |h| h.bg(border))
                            .child(icon(AtlasIcon::X, 12., muted))
                            .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                                close_view.update(cx, |this, cx| {
                                    this.organize = None;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(
                div()
                    .relative()
                    .child(
                        div()
                            .id("organize-body")
                            .max_h(body_height)
                            .overflow_y_scroll()
                            .track_scroll(&scroll)
                            .pr_2()
                            .child(body),
                    )
                    .vertical_scrollbar(&scroll),
            )
            .child(footer.flex_shrink_0());

        self.overlay_scrim_custom(
            "scrim-organize",
            view,
            |this| this.organize = None,
            focus,
            panel.into_any_element(),
            cx,
        )
    }
}
