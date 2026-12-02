//! "Delete from the archive?" confirmation: entries removed from an archive
//! are gone for good, so they get the question the Recycle Bin spares.

use crate::app::App;
use gpui::prelude::*;
use gpui::{div, px, AnyElement, Context, KeyDownEvent, Window};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{h_flex, v_flex, ActiveTheme};

impl App {
    pub(crate) fn render_archive_delete_confirm(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focus = self.overlay_focus(cx);
        let Some((archive, paths)) = self.archive_delete_confirm.as_ref() else {
            return div().into_any_element();
        };
        let (popover, fg, muted, border) = {
            let t = cx.theme();
            (
                t.popover,
                t.popover_foreground,
                t.muted_foreground,
                t.border,
            )
        };
        let archive_name = archive
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let message = match paths.as_slice() {
            [one] => rust_i18n::t!(
                "archive_delete_one",
                name = one.file_name().unwrap_or_default().to_string_lossy(),
                archive = archive_name
            ),
            many => rust_i18n::t!(
                "archive_delete_many",
                count = many.len(),
                archive = archive_name
            ),
        }
        .to_string();
        let view = cx.entity();
        let panel = v_flex()
            .w(px(420.))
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
                match ev.keystroke.key.as_str() {
                    "escape" => this.archive_delete_confirm = None,
                    "enter" => this.confirm_archive_delete(),
                    _ => return,
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .child(
                div()
                    .text_lg()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(rust_i18n::t!("archive_delete_title").to_string()),
            )
            .child(div().text_sm().child(message))
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(rust_i18n::t!("archive_delete_permanent").to_string()),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("archive-delete-cancel")
                            .label(rust_i18n::t!("checksum_cancel").to_string())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.archive_delete_confirm = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("archive-delete-ok")
                            .danger()
                            .label(rust_i18n::t!("archive_delete_action").to_string())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_archive_delete();
                                cx.notify();
                            })),
                    ),
            );
        self.overlay_scrim_custom(
            "scrim-archive-delete",
            view,
            |this| this.archive_delete_confirm = None,
            focus,
            panel.into_any_element(),
            cx,
        )
    }
}
