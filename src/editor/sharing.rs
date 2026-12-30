//! A session on a database. The data is not replicated field by field: every cell commit writes the file, which
//! travels with file sync, and the open views refresh in place when others' copy arrives. The shared document
//! carries only the carets in cells being edited, and keeps the tab from being built again.

use std::path::PathBuf;

use gpui::*;
use ui::collab::{ModelShare, SharedModel};
use ui::table::Table;

use super::{DataTableEditor, TabType};
use crate::table_view::DataTableView;

impl SharedModel for DataTableEditor {
    fn shared_file(&self, _cx: &App) -> Option<PathBuf> {
        self.database_path.clone()
    }

    fn shared_snapshot(&self, _cx: &App) -> Option<serde_json::Value> {
        self.database_path.as_ref()?;
        Some(serde_json::json!({}))
    }

    fn shared_apply(
        &mut self,
        _model: serde_json::Value,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
}

/// Joins the session and follows others' writes to the database file.
pub(super) fn join(
    window: &mut Window,
    cx: &mut Context<DataTableEditor>,
) -> (ModelShare, Task<()>) {
    let share = ui::collab::share_model(&[], window, cx);
    let mut events = engine_fs::subscribe();
    let watch = cx.spawn(async move |this, cx| loop {
        // The bus outlives everyone, so an error means events were missed.
        let event = events.recv().await.ok();
        let alive = this.update(cx, |this: &mut DataTableEditor, cx| {
            let ours = event.as_ref().is_none_or(|e| {
                e.source == engine_fs::events::FsEventSource::Remote
                    && e.kind != engine_fs::FsChangeKind::Deleted
                    && this.database_path.as_ref() == Some(&e.path)
            });
            if ours {
                this.refresh_from_disk(cx);
            }
        });
        if alive.is_err() {
            break;
        }
    });
    (share, watch)
}

impl DataTableEditor {
    /// Reads the database again, keeping the tabs and where they are scrolled.
    fn refresh_from_disk(&mut self, cx: &mut Context<Self>) {
        if self.database_path.is_none() || self.unloaded.is_some() {
            return;
        }
        if let Err(e) = self
            .db
            .reopen()
            .and_then(|()| self.db.introspect_and_register_schemas())
        {
            tracing::error!("Failed to read the database again: {e}");
            return;
        }
        if let Ok(tables) = self.db.list_tables() {
            self.available_tables = tables;
        }
        self.refresh_views(cx);
    }

    /// Shows what the database holds now in every open tab.
    pub(super) fn refresh_views(&mut self, cx: &mut Context<Self>) {
        for tab in &self.open_tabs {
            match &tab.tab_type {
                TabType::Table { view, .. } => view.update(cx, |table, cx| {
                    match table.delegate_mut().refresh_in_place() {
                        Ok(true) => table.refresh(cx),
                        Ok(false) => {}
                        Err(e) => tracing::error!("Failed to refresh rows: {e}"),
                    }
                    // The highlight follows the row, which may have moved or gone.
                    match (table.delegate().state.selected_row, table.selected_row()) {
                        (Some(row), shown) if shown != Some(row) => table.set_selected_row(row, cx),
                        (None, Some(_)) => table.clear_selection(cx),
                        _ => {}
                    }
                    cx.notify();
                }),
                TabType::Query { view, .. } => view.update(cx, |view, cx| view.refresh_results(cx)),
            }
        }
        cx.notify();
    }

    /// Shows others' carets in the cell `view` is editing.
    pub(super) fn follow_cell_carets(
        &self,
        view: &Entity<Table<DataTableView>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.observe_in(view, window, |this, view, window, cx| {
            if let Some((input, name)) = view.read(cx).delegate().caret_target() {
                this.share.caret(&input, &name, window, cx);
            }
        })
        .detach();
    }
}
