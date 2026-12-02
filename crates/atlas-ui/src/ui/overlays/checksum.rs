//! Checksum overlay: MD5 / SHA-1 / SHA-256 / SHA-512 / CRC32 of one file, read
//! once on a worker thread with progress and cancel. Each digest copies on
//! click; "Compare with clipboard" marks the digest that matches a pasted one.

use crate::app::App;
use crate::ui::icons::{icon, AtlasIcon};
use atlas_core::fs::hash::{FileHashes, ALGORITHMS};
use atlas_core::util::display::format_size;
use atlas_model::app_state::BgResult;
use gpui::prelude::*;
use gpui::ColorExt as _;
use gpui::{div, px, AnyElement, Context, KeyDownEvent, MouseButton, Window};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{h_flex, v_flex, ActiveTheme};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) struct ChecksumState {
    path: PathBuf,
    total: u64,
    done: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Result<FileHashes, String>>>>,
    /// `Some(index)` = that digest matches the clipboard; `Some(None)` = none does.
    compare: Option<Option<usize>>,
    copied: Option<usize>,
}

impl Drop for ChecksumState {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl App {
    pub(crate) fn open_checksum(&mut self, path: PathBuf) {
        // reason: one stat of the clicked file, like the Properties overlay.
        #[allow(clippy::disallowed_methods)]
        let meta = std::fs::metadata(&path);
        let total = match meta {
            Ok(m) if m.is_file() => m.len(),
            Ok(_) => {
                self.toast_error(rust_i18n::t!("checksum_files_only").into_owned());
                return;
            }
            Err(e) => {
                self.toast_error(rust_i18n::t!("checksum_failed", detail = e).into_owned());
                return;
            }
        };
        let state = ChecksumState {
            path: path.clone(),
            total,
            done: Arc::default(),
            cancel: Arc::default(),
            result: Arc::default(),
            compare: None,
            copied: None,
        };
        let (done, cancel, result, tx) = (
            state.done.clone(),
            state.cancel.clone(),
            state.result.clone(),
            self.tx.clone(),
        );
        std::thread::spawn(move || {
            let finished = AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while !finished.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
                        std::thread::sleep(std::time::Duration::from_millis(150));
                        let _ = tx.send(BgResult::OverlayWake);
                    }
                });
                let hashed = atlas_core::fs::hash::hash_file(&path, &done, &cancel)
                    .map_err(|e| e.to_string());
                *result.lock().unwrap_or_else(|e| e.into_inner()) = Some(hashed);
                finished.store(true, Ordering::Relaxed);
            });
            let _ = tx.send(BgResult::OverlayWake);
        });
        self.checksum = Some(state);
    }

    fn close_checksum(&mut self) {
        self.checksum = None;
    }

    pub(crate) fn render_checksum(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.checksum.is_none() {
            return div().into_any_element();
        }
        let focus = self.overlay_focus(cx);
        let Some(state) = self.checksum.as_ref() else {
            return div().into_any_element();
        };
        let (popover, fg, muted, border, accent, success, danger) = {
            let t = cx.theme();
            (
                t.popover,
                t.popover_foreground,
                t.muted_foreground,
                t.border,
                t.primary,
                t.success,
                t.danger,
            )
        };
        let view = cx.entity();
        let result = state
            .result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let name = state.path.file_name().map_or_else(
            || state.path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );

        let mut body = v_flex()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .truncate()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(name),
                    )
                    .child(div().text_xs().text_color(muted).child(format!(
                        "{} · {}",
                        state.path.display(),
                        format_size(state.total)
                    ))),
            )
            .child(div().h(px(1.)).w_full().bg(muted.opacity(0.2)));

        match &result {
            None => {
                let done = state.done.load(Ordering::Relaxed);
                let fraction = if state.total == 0 {
                    0.0
                } else {
                    (done as f32 / state.total as f32).clamp(0.0, 1.0)
                };
                body = body.child(
                    v_flex()
                        .gap_2()
                        .child(
                            div().text_xs().text_color(muted).child(
                                rust_i18n::t!(
                                    "checksum_progress",
                                    done = format_size(done),
                                    total = format_size(state.total)
                                )
                                .to_string(),
                            ),
                        )
                        .child(
                            div().h(px(4.)).w_full().rounded_full().bg(border).child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(accent)
                                    .w(gpui::relative(fraction)),
                            ),
                        ),
                );
            }
            Some(Err(error)) => {
                body = body.child(
                    div()
                        .text_xs()
                        .text_color(danger)
                        .child(rust_i18n::t!("checksum_failed", detail = error).to_string()),
                );
            }
            Some(Ok(hashes)) => {
                let mut rows = v_flex().gap(px(6.));
                for (index, algorithm) in ALGORITHMS.iter().enumerate() {
                    let digest = hashes.get(index).to_string();
                    let matched = state.compare == Some(Some(index));
                    let copied = state.copied == Some(index);
                    let copy_view = view.clone();
                    let value = digest.clone();
                    rows = rows.child(
                        h_flex()
                            .id(("checksum-row", index))
                            .gap_2()
                            .items_start()
                            .px_2()
                            .py_1()
                            .rounded(px(crate::ui::RADIUS))
                            .cursor_pointer()
                            .when(matched, |row| row.bg(success.opacity(0.15)))
                            .hover(move |h| h.bg(border.opacity(0.5)))
                            .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    value.clone(),
                                ));
                                copy_view.update(cx, |this, cx| {
                                    if let Some(state) = this.checksum.as_mut() {
                                        state.copied = Some(index);
                                    }
                                    cx.notify();
                                });
                            })
                            .child(
                                div()
                                    .w(px(64.))
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(*algorithm),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .font_family("Geist Mono")
                                    .text_color(if matched { success } else { fg })
                                    .child(digest),
                            )
                            .child(div().flex_shrink_0().child(if matched || copied {
                                icon(AtlasIcon::Check, 12., success)
                            } else {
                                icon(AtlasIcon::Copy, 12., muted)
                            })),
                    );
                }
                body = body.child(rows);
                if state.compare == Some(None) {
                    body = body.child(
                        div()
                            .text_xs()
                            .text_color(danger)
                            .child(rust_i18n::t!("checksum_no_match").to_string()),
                    );
                }
            }
        }

        let finished = result.as_ref().is_some_and(Result::is_ok);
        let close_view = view.clone();
        let panel = v_flex()
            .w(px(560.))
            .max_w(window.viewport_size().width - px(32.))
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
                    this.close_checksum();
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(rust_i18n::t!("checksum_title").to_string()),
                    )
                    .child(
                        div()
                            .id("checksum-close")
                            .size(px(22.))
                            .rounded(px(crate::ui::RADIUS))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(muted)
                            .cursor_pointer()
                            .hover(move |h| h.bg(border).text_color(fg))
                            .child(icon(AtlasIcon::X, 12., muted))
                            .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                                close_view.update(cx, |this, cx| {
                                    this.close_checksum();
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(body)
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .when(finished, |row| {
                        row.child(
                            Button::new("checksum-compare")
                                .label(rust_i18n::t!("checksum_compare_clipboard").to_string())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let text = cx
                                        .read_from_clipboard()
                                        .and_then(|item| item.text())
                                        .unwrap_or_default();
                                    if let Some(state) = this.checksum.as_mut() {
                                        let result = state
                                            .result
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .clone();
                                        if let Some(Ok(hashes)) = result {
                                            state.compare = Some(hashes.find_match(&text));
                                        }
                                    }
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        Button::new("checksum-done")
                            .primary()
                            .label(
                                rust_i18n::t!(if finished {
                                    "properties_close"
                                } else {
                                    "checksum_cancel"
                                })
                                .to_string(),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_checksum();
                                cx.notify();
                            })),
                    ),
            );

        self.overlay_scrim_custom(
            "scrim-checksum",
            view,
            |this| this.close_checksum(),
            focus,
            panel.into_any_element(),
            cx,
        )
    }
}
