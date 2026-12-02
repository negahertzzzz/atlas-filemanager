//! Editing the archive a tab shows (zip, 7z, tar): delete, rename and paste,
//! on a blocking worker. See `atlas_core::fs::archive::edit`.

use crate::app::App;
use atlas_core::fs::archive::edit;
use atlas_model::app_state::BgResult;
use atlas_model::location::Location;
use std::path::PathBuf;

pub(crate) enum ArchiveEdit {
    Delete(Vec<PathBuf>),
    Rename {
        from: PathBuf,
        new_name: String,
    },
    Add {
        sources: Vec<PathBuf>,
        inner_dir: PathBuf,
    },
}

impl App {
    /// The focused tab's archive and inner folder, when that archive can be edited.
    pub(crate) fn focused_editable_archive(&self) -> Option<(PathBuf, PathBuf)> {
        match &self.state.active_tab_data()?.location {
            Location::Archive { archive, inner } if edit::is_editable(archive) => {
                Some((archive.clone(), inner.clone()))
            }
            _ => None,
        }
    }

    /// Asks before deleting the selection from the focused archive: entries
    /// removed from an archive do not go to the Recycle Bin.
    pub(crate) fn request_archive_delete(&mut self) {
        let Some((archive, _)) = self.focused_editable_archive() else {
            self.toast_error(rust_i18n::t!("root_delete_archive_error").into());
            return;
        };
        let paths = self.selected_paths();
        if !paths.is_empty() {
            self.archive_delete_confirm = Some((archive, paths));
        }
    }

    pub(crate) fn confirm_archive_delete(&mut self) {
        if let Some((archive, paths)) = self.archive_delete_confirm.take() {
            self.run_archive_edit(archive, ArchiveEdit::Delete(paths));
        }
    }

    /// Adds the files on the clipboard to the focused archive's open folder.
    pub(crate) fn paste_into_archive(&mut self) {
        let Some((archive, inner_dir)) = self.focused_editable_archive() else {
            self.toast_error(rust_i18n::t!("root_paste_archive_error").into());
            return;
        };
        #[cfg(windows)]
        let sources = crate::dnd::windows::ole_clipboard::get_clipboard_files()
            .map(|c| c.paths)
            .unwrap_or_default();
        // shortcut: off Windows only Atlas' own copy is read; reading the system
        // clipboard there needs the async path `paste_files` takes.
        #[cfg(not(windows))]
        let sources = self
            .state
            .ops
            .clipboard
            .as_ref()
            .filter(|c| c.remote_id.is_none())
            .map(|c| c.paths.clone())
            .unwrap_or_default();
        if !sources.is_empty() {
            self.run_archive_edit(archive, ArchiveEdit::Add { sources, inner_dir });
        }
    }

    pub(crate) fn run_archive_edit(&mut self, archive: PathBuf, op: ArchiveEdit) {
        if !self.archive_edits_running.insert(archive.clone()) {
            self.toast_info(rust_i18n::t!("archive_edit_busy").into_owned());
            return;
        }
        self.toast_info(rust_i18n::t!("archive_edit_running").into_owned());
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let path = archive.clone();
            let result = tokio::task::spawn_blocking(move || match op {
                ArchiveEdit::Delete(paths) => edit::delete(&path, &paths).map(drop),
                ArchiveEdit::Rename { from, new_name } => edit::rename(&path, &from, &new_name),
                ArchiveEdit::Add { sources, inner_dir } => {
                    edit::add(&path, &sources, &inner_dir).map(drop)
                }
            })
            .await;
            let error = match result {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(format!("{e:#}")),
                Err(e) => Some(e.to_string()),
            };
            let _ = tx.send(BgResult::ArchiveEdited { archive, error });
        });
    }

    pub(crate) fn finish_archive_edit(&mut self, archive: PathBuf, error: Option<String>) {
        self.archive_edits_running.remove(&archive);
        if let Some(detail) = error {
            self.toast_error(rust_i18n::t!("archive_edit_failed", detail = detail).into_owned());
        }
        let tabs: Vec<_> = self
            .state
            .pane_tree
            .tiles
            .iter()
            .filter_map(|(id, tile)| match tile {
                atlas_model::layout_tree::Tile::Pane(p) => matches!(
                    &p.location,
                    Location::Archive { archive: a, .. } if *a == archive
                )
                .then_some(*id),
                _ => None,
            })
            .collect();
        self.process_actions(tabs.into_iter().map(crate::input::action::Action::Refresh));
    }
}
