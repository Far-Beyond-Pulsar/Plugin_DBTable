use crate::{
    database::{DatabaseManager, ReadDatabase},
    query_editor::QueryEditorView,
    reflection::TypeSchema,
    table_view::{keeping_selection, DataTableView},
    workspace_panels::{QueryPanelWrapper, TablePanelWrapper, WelcomePanelWrapper},
};
use editor_task_queue::{TaskDescription, TaskDuration};
use gpui::{prelude::*, *};
use plugin_editor_api::{DocumentId, EditorMenu, EditorMenuStrip, Redo, Undo, UndoService};
use rust_i18n::t;
use std::collections::HashMap;
use std::path::PathBuf;
use ui::{
    button::{Button, ButtonVariants},
    dock::{DockChannel, Panel, PanelEvent},
    h_flex,
    table::{Table, TableEvent},
    v_flex, ActiveTheme, Disableable, Icon, IconName, Sizable,
};

mod sharing;

use ui_common::in_task::InTask as _;
use ui_common::{chrome, tokens};

#[derive(Clone, Debug)]
enum TabType {
    Table {
        name: String,
        view: Entity<Table<DataTableView>>,
    },
    Query {
        number: usize,
        view: Entity<QueryEditorView>,
    },
}

struct EditorTab {
    tab_type: TabType,
}

pub struct DataTableEditor {
    pub db: DatabaseManager,
    available_tables: Vec<String>,
    open_tabs: Vec<EditorTab>,
    active_tab_idx: Option<usize>,
    next_tab_id: usize,
    pub database_path: Option<PathBuf>,
    focus_handle: FocusHandle,
    /// Internal workspace for draggable tabs
    workspace: Option<Entity<ui::workspace::Workspace>>,
    /// Track if workspace has been initialized
    workspace_initialized: bool,
    /// Track which databases are expanded (using database name as key)
    expanded_databases: HashMap<String, bool>,
    /// The session: carets in cells, and the watch on the database file.
    share: ui::collab::ModelShare,
    _database_events: Task<()>,
    /// Why there is no database to show: it is being read, or could not be.
    unloaded: Option<Unloaded>,
    load: Option<Task<()>>,
}

enum Unloaded {
    Reading,
    Failed(String),
}

impl DataTableEditor {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let db = DatabaseManager::in_memory().expect("Failed to create in-memory database");

        // Create internal workspace for table/query tabs
        let workspace = cx.new(|cx| {
            ui::workspace::Workspace::new_with_channel(
                "table-editor-workspace",
                DockChannel(5), // Unique channel for table editor
                window,
                cx,
            )
        });

        let (share, database_events) = sharing::join(window, cx);

        Self {
            db,
            available_tables: Vec::new(),
            open_tabs: Vec::new(),
            active_tab_idx: None,
            next_tab_id: 0,
            database_path: None,
            focus_handle: cx.focus_handle(),
            workspace: Some(workspace),
            workspace_initialized: false,
            expanded_databases: HashMap::new(),
            share,
            _database_events: database_events,
            unloaded: None,
            load: None,
        }
    }

    /// The editor of the database at `path`, which is opened and read in an
    /// editor task. Until then, or if it fails, the tab only says so.
    pub fn open_database(path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::new(window, cx);
        // Initialize with database expanded by default
        if let Some(db_name) = path.file_stem().and_then(|s| s.to_str()) {
            this.expanded_databases.insert(db_name.to_string(), true);
        }
        this.database_path = Some(path.clone());
        this.unloaded = Some(Unloaded::Reading);
        this.load = Some(cx.try_in_task(
            TaskDescription::new(
                t!("Table.Task.OpenDatabase").to_string(),
                "table editor",
                TaskDuration::Short,
            ),
            move |ctx| {
                ctx.set_phase(t!("Table.Task.ReadingTables").to_string());
                ReadDatabase::read(path).map_err(|e| e.to_string())
            },
            |this: &mut Self, read, cx| {
                match read.unwrap_or_else(|failed| Err(failed.to_string())) {
                    Ok(read) => {
                        let history = this.db.history.clone();
                        (this.db, this.available_tables) = read.into_manager(history);
                        this.unloaded = None;
                    }
                    Err(error) => {
                        tracing::error!("Failed to open database: {error}");
                        this.unloaded = Some(Unloaded::Failed(error));
                    }
                }
                cx.notify();
            },
        ));
        this
    }

    /// Use the host's undo histories: this database's is registered there.
    pub fn set_undo_service(&self, service: &UndoService) {
        if let Some(path) = &self.database_path {
            service.adopt(&DocumentId::for_path(path), &self.db.history);
        }
    }

    /// Undo or Redo of the keys and the menu. The keys reach the editor before
    /// a text field in it, where they act on the text: the field's own binding
    /// has its turn when the editor lets the action pass.
    fn step_or_leave_to_field(&mut self, forward: bool, window: &Window, cx: &mut Context<Self>) {
        if window.context_stack().iter().any(|c| c.contains("Input")) {
            cx.propagate();
        } else {
            self.step(forward, cx);
        }
    }

    /// Take the last edit of the database back, or make the last one taken
    /// back again.
    pub fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        match self.db.step(forward) {
            Ok(true) => {}
            Ok(false) => tracing::warn!("table editor: nothing left of that edit to step through"),
            Err(e) => tracing::error!("Failed to undo or redo: {e}"),
        }
        self.refresh_views(cx);
    }

    pub fn register_type_schema(&mut self, schema: TypeSchema) -> anyhow::Result<()> {
        self.db.register_type(schema)?;
        self.available_tables = self.db.list_tables()?;
        Ok(())
    }

    /// Add pending tabs to the first available TabPanel
    fn add_pending_tabs_to_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_tabs.is_empty() || !self.workspace_initialized {
            return;
        }

        // Find the first TabPanel in the workspace and add new tabs to it
        if let Some(workspace) = self.workspace.clone() {
            let _num_existing_panels = self.open_tabs.len() - 1; // All but the last one

            // Get the last tab that was just added
            if let Some(last_tab) = self.open_tabs.last() {
                let panel: std::sync::Arc<dyn ui::dock::PanelView> = match &last_tab.tab_type {
                    TabType::Table { name, view } => {
                        let panel =
                            cx.new(|cx| TablePanelWrapper::new(name.clone(), view.clone(), cx));
                        std::sync::Arc::new(panel)
                    }
                    TabType::Query { number, view } => {
                        let panel = cx.new(|cx| QueryPanelWrapper::new(*number, view.clone(), cx));
                        std::sync::Arc::new(panel)
                    }
                };

                // Defer adding the panel to avoid reentrant updates
                window.defer(cx, move |window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        let dock_area = workspace.dock_area();

                        // Get the first TabPanel from the center items
                        if let Some(tab_panel) = dock_area.read(cx).items().left_top_tab_panel(cx) {
                            tab_panel.update(cx, |tab_panel, cx| {
                                tab_panel.add_panel(panel, window, cx);
                            });
                        }
                    });
                });
            }
        }
    }

    /// Initialize/reinitialize workspace with current tabs
    fn initialize_workspace_once(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace_initialized {
            return;
        }

        if let Some(ref workspace) = self.workspace {
            workspace.update(cx, |workspace, cx| {
                let dock_area = workspace.dock_area().downgrade();

                if self.open_tabs.is_empty() {
                    // Show welcome panel when no tabs
                    let welcome_panel = cx.new(WelcomePanelWrapper::new);

                    workspace.initialize(
                        ui::dock::DockItem::tabs(
                            vec![std::sync::Arc::new(welcome_panel)
                                as std::sync::Arc<dyn ui::dock::PanelView>],
                            Some(0),
                            &dock_area,
                            window,
                            cx,
                        ),
                        None,
                        None,
                        None,
                        window,
                        cx,
                    );
                } else {
                    // Create panels for all open tabs
                    let tab_panels: Vec<std::sync::Arc<dyn ui::dock::PanelView>> = self
                        .open_tabs
                        .iter()
                        .map(|tab| match &tab.tab_type {
                            TabType::Table { name, view } => {
                                let panel = cx.new(|cx| {
                                    TablePanelWrapper::new(name.clone(), view.clone(), cx)
                                });
                                std::sync::Arc::new(panel)
                                    as std::sync::Arc<dyn ui::dock::PanelView>
                            }
                            TabType::Query { number, view } => {
                                let panel =
                                    cx.new(|cx| QueryPanelWrapper::new(*number, view.clone(), cx));
                                std::sync::Arc::new(panel)
                                    as std::sync::Arc<dyn ui::dock::PanelView>
                            }
                        })
                        .collect();

                    workspace.initialize(
                        ui::dock::DockItem::tabs(
                            tab_panels,
                            self.active_tab_idx,
                            &dock_area,
                            window,
                            cx,
                        ),
                        None,
                        None,
                        None,
                        window,
                        cx,
                    );
                }
            });

            self.workspace_initialized = true;
        }
    }

    pub fn select_table(
        &mut self,
        table_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        // Check if table is already open
        if let Some(idx) = self.open_tabs.iter().position(
            |tab| matches!(&tab.tab_type, TabType::Table { name, .. } if name == &table_name),
        ) {
            self.active_tab_idx = Some(idx);
            cx.notify();
            return Ok(());
        }

        // Check if schema exists for this table
        if self.db.get_schema(&table_name).is_none() {
            return Err(anyhow::anyhow!(
                "No schema registered for table '{}'",
                table_name
            ));
        }

        // Create new tab
        let delegate = DataTableView::new(self.db.clone(), table_name.clone())?;
        let table_view = cx.new(|cx| {
            let mut table = Table::new(delegate, window, cx);
            table.col_fixed = true;
            table.col_resizable = true;
            table.sortable = true;
            // Delete, Duplicate and Copy act on the table's selected row, which a selected column
            // would leave in place without its highlight.
            cx.subscribe_self(|table: &mut Table<DataTableView>, event: &TableEvent, cx| {
                if let TableEvent::SelectColumn(_) = event {
                    table.clear_selection(cx);
                }
            })
            .detach();
            // A cell still being edited is written as the table goes.
            cx.on_release(|table: &mut Table<DataTableView>, cx| {
                table.delegate_mut().finish_edit(cx)
            })
            .detach();
            cx.on_app_quit(|table, cx| {
                table.delegate_mut().finish_edit(cx);
                async {}
            })
            .detach();
            table
        });

        self.follow_cell_carets(&table_view, window, cx);

        let tab_type = TabType::Table {
            name: table_name.clone(),
            view: table_view,
        };

        let tab = EditorTab {
            tab_type: tab_type.clone(),
        };

        self.next_tab_id += 1;
        self.open_tabs.push(tab);
        self.active_tab_idx = Some(self.open_tabs.len() - 1);

        // Add the new tab to the workspace efficiently
        self.add_pending_tabs_to_workspace(window, cx);

        cx.notify();

        Ok(())
    }

    pub fn open_query_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query_view = cx.new(|cx| QueryEditorView::new(self.db.clone(), window, cx));

        let tab_type = TabType::Query {
            number: self.next_tab_id,
            view: query_view,
        };

        let tab = EditorTab {
            tab_type: tab_type.clone(),
        };

        self.next_tab_id += 1;
        self.open_tabs.push(tab);
        self.active_tab_idx = Some(self.open_tabs.len() - 1);

        // Add the new tab to the workspace efficiently
        self.add_pending_tabs_to_workspace(window, cx);

        cx.notify();
    }

    pub fn close_tab(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        if tab_idx < self.open_tabs.len() {
            self.open_tabs.remove(tab_idx);

            // Adjust active tab
            if self.open_tabs.is_empty() {
                self.active_tab_idx = None;
            } else if let Some(active) = self.active_tab_idx {
                if active >= self.open_tabs.len() {
                    self.active_tab_idx = Some(self.open_tabs.len() - 1);
                }
            }
            cx.notify();
        }
    }

    /// Write the cell being edited in the tab in front and give the editor the
    /// keys, so that Undo acts on what is done to the rows next. A value that
    /// cannot be written stays in edit, or goes when `drop_rejected`.
    fn leave_cell(&mut self, drop_rejected: bool, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.active_tab_idx.and_then(|idx| self.open_tabs.get(idx));
        if let Some(TabType::Table { view, .. }) = tab.map(|tab| &tab.tab_type) {
            let left = view.update(cx, |table, cx| {
                keeping_selection(table, cx, |cell, cx| {
                    if drop_rejected {
                        cell.finish_edit(cx);
                        return true;
                    }
                    cell.save_editing_cell(cx).is_ok()
                })
            });
            if left {
                self.focus_handle.focus(window, cx);
            }
        }
    }

    pub fn add_new_row(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        self.leave_cell(false, window, cx);
        if let Some(active_idx) = self.active_tab_idx {
            if let Some(tab) = self.open_tabs.get(active_idx) {
                if let TabType::Table { view, .. } = &tab.tab_type {
                    view.update(cx, |table, cx| {
                        if let Err(e) = keeping_selection(table, cx, |rows, _| rows.add_new_row()) {
                            tracing::error!("Failed to add row: {}", e);
                        } else {
                            cx.notify();
                        }
                    });
                }
            }
        }
        Ok(())
    }

    pub fn delete_selected_row(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        // A value typed into the row comes back with it.
        self.leave_cell(true, window, cx);
        if let Some(active_idx) = self.active_tab_idx {
            if let Some(tab) = self.open_tabs.get(active_idx) {
                if let TabType::Table { view, .. } = &tab.tab_type {
                    view.update(cx, |table, cx| {
                        if let Some(selected_row) = table.selected_row() {
                            if let Err(e) = table.delegate_mut().delete_row(selected_row) {
                                tracing::error!("Failed to delete row: {}", e);
                            } else {
                                table.clear_selection(cx);
                            }
                        }
                    });
                }
            }
        }
        Ok(())
    }

    pub fn refresh_data(&mut self, cx: &mut Context<Self>) -> anyhow::Result<()> {
        if let Some(active_idx) = self.active_tab_idx {
            if let Some(tab) = self.open_tabs.get(active_idx) {
                if let TabType::Table { view, .. } = &tab.tab_type {
                    view.update(cx, |table, cx| {
                        if let Err(e) =
                            keeping_selection(table, cx, |rows, _| rows.refresh_rows(0, 1000))
                        {
                            tracing::error!("Failed to refresh rows: {}", e);
                        }
                        cx.notify();
                    });
                }
            }
        }
        Ok(())
    }

    pub fn duplicate_selected_row(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        self.leave_cell(false, window, cx);
        if let Some(active_idx) = self.active_tab_idx {
            if let Some(tab) = self.open_tabs.get(active_idx) {
                if let TabType::Table { view, .. } = &tab.tab_type {
                    view.update(cx, |table, cx| {
                        if let Some(selected_row) = table.selected_row() {
                            if let Err(e) = keeping_selection(table, cx, |rows, _| {
                                rows.duplicate_row(selected_row)
                            }) {
                                tracing::error!("Failed to duplicate row: {}", e);
                            } else {
                                tracing::debug!("✓ Row duplicated successfully");
                            }
                        }
                        cx.notify();
                    });
                }
            }
        }
        Ok(())
    }

    pub fn copy_row_as_sql(&mut self, cx: &mut Context<Self>) {
        if let Some(active_idx) = self.active_tab_idx {
            if let Some(tab) = self.open_tabs.get(active_idx) {
                if let TabType::Table { view, .. } = &tab.tab_type {
                    view.update(cx, |table, cx| {
                        if let Some(selected_row) = table.selected_row() {
                            if let Some(sql) = table.delegate().copy_row_as_insert(selected_row) {
                                cx.write_to_clipboard(ClipboardItem::new_string(sql));
                            }
                        }
                        cx.notify();
                    });
                }
            }
        }
    }

    pub fn get_table_stats(&self, cx: &App) -> String {
        if let Some(active_idx) = self.active_tab_idx {
            if let Some(tab) = self.open_tabs.get(active_idx) {
                if let TabType::Table { view, .. } = &tab.tab_type {
                    return view.read(cx).delegate().get_table_stats();
                }
            }
        }
        rust_i18n::t!("Table.Stats.NoSelection").to_string()
    }

    fn edit_menu(&self) -> EditorMenuStrip {
        EditorMenuStrip::new("table-editor-menus")
            .menu(
                EditorMenu::new(t!("Table.Menu.Edit").to_string()).undo_redo(
                    t!("Table.Menu.Undo").to_string(),
                    t!("Table.Menu.Redo").to_string(),
                    Some(self.db.history.clone() as _),
                ),
            )
            .action_context(self.focus_handle.clone())
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_table_tab = self
            .active_tab_idx
            .and_then(|idx| {
                self.open_tabs
                    .get(idx)
                    .map(|tab| matches!(tab.tab_type, TabType::Table { .. }))
            })
            .unwrap_or(false);

        chrome::toolbar(cx)
            .gap_2()
            .child(self.edit_menu())
            .child(chrome::divider(cx))
            .child(
                Button::new("add-row")
                    .icon(IconName::Plus)
                    .label(t!("Table.Toolbar.AddRow").to_string())
                    .small()
                    .primary()
                    .disabled(!is_table_tab)
                    .on_click(cx.listener(|editor, _, window, cx| {
                        if let Err(e) = editor.add_new_row(window, cx) {
                            tracing::error!("Failed to add row: {}", e);
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("duplicate-row")
                    .icon(IconName::Copy)
                    .label(t!("Table.Toolbar.Duplicate").to_string())
                    .tooltip(t!("Table.Toolbar.DuplicateTooltip").to_string())
                    .small()
                    .outline()
                    .disabled(!is_table_tab)
                    .on_click(cx.listener(|editor, _, window, cx| {
                        if let Err(e) = editor.duplicate_selected_row(window, cx) {
                            tracing::error!("Failed to duplicate row: {}", e);
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("delete-row")
                    .icon(IconName::Trash)
                    .label(t!("Table.Toolbar.Delete").to_string())
                    .small()
                    .outline()
                    .disabled(!is_table_tab)
                    .on_click(cx.listener(|editor, _, window, cx| {
                        if let Err(e) = editor.delete_selected_row(window, cx) {
                            tracing::error!("Failed to delete row: {}", e);
                        }
                        cx.notify();
                    })),
            )
            .child(chrome::divider(cx))
            .child(
                Button::new("copy-as-insert")
                    .icon(IconName::Code)
                    .label(t!("Table.Toolbar.CopyAsSql").to_string())
                    .tooltip(t!("Table.Toolbar.CopyAsSqlTooltip").to_string())
                    .small()
                    .outline()
                    .disabled(!is_table_tab)
                    .on_click(cx.listener(|editor, _, _, cx| {
                        editor.copy_row_as_sql(cx);
                        cx.notify();
                    })),
            )
            .child(chrome::divider(cx))
            .child(
                Button::new("refresh")
                    .icon(IconName::Refresh)
                    .label(t!("Table.Toolbar.Refresh").to_string())
                    .small()
                    .outline()
                    .disabled(!is_table_tab)
                    .on_click(cx.listener(|editor, _, _, cx| {
                        if let Err(e) = editor.refresh_data(cx) {
                            tracing::error!("Failed to refresh: {}", e);
                        }
                        cx.notify();
                    })),
            )
            .child(chrome::divider(cx))
            .child(
                Button::new("new-query")
                    .icon(IconName::Code)
                    .label(t!("Table.Toolbar.NewQuery").to_string())
                    .small()
                    .outline()
                    .on_click(cx.listener(|editor, _, window, cx| {
                        editor.open_query_tab(window, cx);
                    })),
            )
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let db_name = self
            .database_path
            .as_ref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("In-Memory Database")
            .to_string();
        // `db_name` also keys the expanded state, so only what is drawn is translated.
        let shown_name = if self.database_path.is_some() {
            db_name.clone()
        } else {
            t!("Table.Sidebar.InMemory").to_string()
        };

        let is_expanded = self
            .expanded_databases
            .get(&db_name)
            .copied()
            .unwrap_or(true);

        v_flex()
            .w_64()
            .h_full()
            .bg(cx.theme().muted.opacity(0.2))
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                chrome::titled_header(
                    IconName::Database,
                    t!("Table.Sidebar.Explorer").to_string(),
                    cx,
                )
            )
            .child(
                // Database item (like a folder)
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(28.0))
                    .pl_3()
                    .pr_3()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().accent.opacity(0.5)))
                    .child(
                        Icon::new(IconName::Database)
                            .size(tokens::ICON_BUTTON)
                            .text_color(cx.theme().foreground)
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().foreground)
                            .child(shown_name.clone())
                    )
                    .on_mouse_down(gpui::MouseButton::Left, {
                        let db_name = db_name.clone();
                        cx.listener(move |this, _, _, cx| {
                            let current = this.expanded_databases.get(&db_name).copied().unwrap_or(true);
                            this.expanded_databases.insert(db_name.clone(), !current);
                            cx.notify();
                        })
                    })
            )
            .child(
                // Tables (like files in a folder)
                v_flex()
                    .flex_1()
                    .when(is_expanded, |content| {
                        content.children(self.available_tables.iter().enumerate().map(|(idx, table)| {
                            let is_open = self.open_tabs.iter().any(|tab| {
                                matches!(&tab.tab_type, TabType::Table { name, .. } if name == table)
                            });
                            let table_name = table.clone();

                            div()
                                .id(("table-item", idx))
                                .flex()
                                .items_center()
                                .gap_2()
                                .h(px(28.0))
                                .pl_7() // Indented to show hierarchy
                                .pr_3()
                                .rounded_md()
                                .cursor_pointer()
                                .when(is_open, |style| style.bg(cx.theme().accent))
                                .when(!is_open, |style| {
                                    style.hover(|style| style.bg(cx.theme().accent.opacity(0.5)))
                                })
                                .child(
                                    Icon::new(IconName::Table)
                                        .size(tokens::ICON_BUTTON)
                                        .when(is_open, |icon| icon.text_color(cx.theme().accent_foreground))
                                        .when(!is_open, |icon| icon.text_color(cx.theme().foreground))
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .when(is_open, |style| style.text_color(cx.theme().accent_foreground))
                                        .when(!is_open, |style| style.text_color(cx.theme().foreground))
                                        .child(table.clone())
                                )
                                .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |editor, _, window, cx| {
                                    if let Err(e) = editor.select_table(table_name.clone(), window, cx) {
                                        tracing::error!("Failed to select table: {}", e);
                                    }
                                }))
                        }))
                    })
            )
            .child(
                // Footer with database path
                div()
                    .w_full()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(shown_name)
                    )
            )
    }
}

impl Panel for DataTableEditor {
    fn panel_name(&self) -> &'static str {
        "Database Editor"
    }

    fn title(&self, _window: &Window, _cx: &App) -> AnyElement {
        let title = if let Some(path) = &self.database_path {
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| t!("Table.Panel.Database").to_string())
        } else {
            t!("Table.Panel.Database").to_string()
        };

        div().child(title).into_any_element()
    }

    fn tab_name(&self, _cx: &App) -> Option<SharedString> {
        let stem = self.database_path.as_ref()?.file_stem()?.to_str()?;
        Some(stem.to_string().into())
    }

    fn tab_unsaved(&self, cx: &App) -> bool {
        self.open_tabs.iter().any(|tab| match &tab.tab_type {
            TabType::Table { view, .. } => view.read(cx).delegate().has_rejected_edit(cx),
            TabType::Query { .. } => false,
        })
    }

    fn dump(&self, _cx: &App) -> ui::dock::PanelState {
        ui::dock::PanelState {
            panel_name: self.panel_name().to_string(),
            ..Default::default()
        }
    }
}

impl DataTableEditor {
    /// Plugin-specific save method
    pub fn plugin_save(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Result<(), plugin_editor_api::PluginError> {
        // Database changes are auto-committed, so no explicit save needed
        // This could be extended to save query tabs or editor state in the future
        tracing::debug!("Table editor save called (changes auto-committed)");
        Ok(())
    }

    /// Plugin-specific reload method
    pub fn plugin_reload(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), plugin_editor_api::PluginError> {
        // Refresh all open tables
        if let Err(e) = self.refresh_data(cx) {
            tracing::error!("Failed to reload table data: {}", e);
            return Err(plugin_editor_api::PluginError::Other {
                message: format!("Failed to reload: {}", e),
            });
        }

        // Refresh the list of available tables
        if let Ok(tables) = self.db.list_tables() {
            self.available_tables = tables;
        }

        tracing::debug!("Table editor reloaded successfully");
        cx.notify();
        Ok(())
    }
}

impl Focusable for DataTableEditor {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for DataTableEditor {}

impl Render for DataTableEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(state) = &self.unloaded {
            let (text, color) = match state {
                Unloaded::Reading => (
                    t!("Table.Load.Opening").to_string(),
                    cx.theme().muted_foreground,
                ),
                Unloaded::Failed(error) => (
                    t!("Table.Load.Failed", error = error).to_string(),
                    cx.theme().danger,
                ),
            };
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .p_4()
                .bg(cx.theme().background)
                .text_color(color)
                .child(text)
                .into_any_element();
        }
        // Initialize workspace on first render
        self.initialize_workspace_once(window, cx);

        let toolbar = self.render_toolbar(cx);
        let sidebar = self.render_sidebar(cx);

        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Undo, window, cx| {
                this.step_or_leave_to_field(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &Redo, window, cx| {
                this.step_or_leave_to_field(true, window, cx)
            }))
            .child(toolbar)
            .child(
                h_flex().flex_1().w_full().child(sidebar).child(
                    div()
                        .flex_1()
                        .h_full()
                        .when_some(self.workspace.clone(), |this, workspace| {
                            this.child(workspace)
                        }),
                ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod undo_tests {
    // Named one by one: a glob would bring in gpui's own `test` attribute.
    use super::DataTableEditor;
    use crate::reflection::{SqlType, TypeSchema};
    use gpui::{
        AppContext as _, Entity, Focusable as _, Modifiers, TestAppContext, VisualTestContext,
    };
    use serde_json::json;

    /// The editor of a table with the rows "a" and "b", open and in front, in
    /// a window with the keys the host binds.
    fn open(cx: &mut TestAppContext) -> (Entity<DataTableEditor>, &mut VisualTestContext) {
        cx.update(|cx| {
            ui::init(cx);
            ui::themes::init(cx);
            plugin_editor_api::bind_undo_keys(cx);
        });
        let mut editor = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let entity = cx.new(|cx| {
                let mut editor = DataTableEditor::new(window, cx);
                let mut things = TypeSchema::new("Thing");
                things.table_name = "things".into();
                things.add_field("name", SqlType::Text, true);
                editor.register_type_schema(things).unwrap();
                for name in ["a", "b"] {
                    editor.db.insert_row("things", vec![json!(name)]).unwrap();
                }
                plugin_editor_api::undo::lock(&editor.db.history).clear();
                editor.select_table("things".into(), window, cx).unwrap();
                editor
            });
            editor = Some(entity.clone());
            ui::Root::new(entity.into(), window, cx)
        });
        cx.run_until_parked();
        (editor.unwrap(), cx)
    }

    /// The names the open tab shows.
    fn shown(editor: &Entity<DataTableEditor>, cx: &VisualTestContext) -> Vec<String> {
        editor.read_with(cx, |editor, cx| {
            let super::TabType::Table { view, .. } = &editor.open_tabs[0].tab_type else {
                panic!("a table");
            };
            let rows = view.read(cx).delegate().rows();
            rows.iter()
                .map(|row| row.cells[0].display.clone())
                .collect()
        })
    }

    fn table(
        editor: &Entity<DataTableEditor>,
        cx: &VisualTestContext,
    ) -> Entity<ui::table::Table<crate::table_view::DataTableView>> {
        editor.read_with(cx, |editor, _| match &editor.open_tabs[0].tab_type {
            super::TabType::Table { view, .. } => view.clone(),
            super::TabType::Query { .. } => panic!("a table"),
        })
    }

    #[gpui::test]
    fn a_deleted_row_comes_back_with_the_keys_and_the_menu(cx: &mut TestAppContext) {
        let (editor, cx) = open(cx);
        // A click on a cell selects its row and starts to edit it.
        let view = table(&editor, cx);
        view.update_in(cx, |table, window, cx| {
            table.set_selected_row(0, cx);
            table.delegate_mut().start_edit_cell(0, 1, window, cx);
            cx.notify();
        });
        cx.run_until_parked();
        editor.update_in(cx, |editor, window, cx| {
            editor.delete_selected_row(window, cx).unwrap()
        });
        cx.run_until_parked();
        assert_eq!(shown(&editor, cx), ["b"]);
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(shown(&editor, cx), ["a", "b"]);
        cx.simulate_keystrokes("secondary-shift-z");
        assert_eq!(shown(&editor, cx), ["b"]);
        cx.run_until_parked();

        let menu = format!("editor-menu-{}", rust_i18n::t!("Table.Menu.Edit"));
        let button = cx.debug_bounds(menu.leak()).expect("the Edit menu");
        cx.simulate_click(button.center(), Modifiers::none());
        cx.run_until_parked();
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        assert_eq!(shown(&editor, cx), ["a", "b"]);
    }

    #[gpui::test]
    fn copying_a_row_puts_its_sql_on_the_clipboard(cx: &mut TestAppContext) {
        let (editor, cx) = open(cx);
        let view = table(&editor, cx);
        let sql = view.update(cx, |table, cx| {
            table.set_selected_row(1, cx);
            table
                .delegate()
                .copy_row_as_insert(1)
                .expect("the row as SQL")
        });
        assert!(
            sql.starts_with("INSERT INTO") && sql.contains("'b'"),
            "{sql}"
        );
        editor.update(cx, |editor, cx| editor.copy_row_as_sql(cx));
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied, Some(sql));
    }

    #[gpui::test]
    fn delete_takes_the_row_the_table_highlights(cx: &mut TestAppContext) {
        let (editor, cx) = open(cx);
        let view = table(&editor, cx);
        view.update(cx, |table, cx| table.set_selected_row(1, cx));
        cx.run_until_parked();
        editor.update_in(cx, |editor, window, cx| {
            editor.delete_selected_row(window, cx).unwrap()
        });
        cx.run_until_parked();
        assert_eq!(shown(&editor, cx), ["a"]);
        let highlighted = view.read_with(cx, |table, _| table.selected_row());
        assert_eq!(highlighted, None, "nothing is left to act on");
    }

    #[gpui::test]
    fn delete_after_escape_takes_no_row(cx: &mut TestAppContext) {
        let (editor, cx) = open(cx);
        let view = table(&editor, cx);
        view.update_in(cx, |table, window, cx| {
            table.set_selected_row(1, cx);
            table.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        assert_eq!(view.read_with(cx, |table, _| table.selected_row()), None);
        editor.update_in(cx, |editor, window, cx| {
            editor.delete_selected_row(window, cx).unwrap()
        });
        assert_eq!(shown(&editor, cx), ["a", "b"]);
    }

    #[gpui::test]
    fn delete_after_selecting_a_column_takes_no_row(cx: &mut TestAppContext) {
        let (editor, cx) = open(cx);
        let view = table(&editor, cx);
        view.update(cx, |table, cx| table.set_selected_row(1, cx));
        view.update(cx, |table, cx| table.set_selected_col(1, cx));
        cx.run_until_parked();
        editor.update_in(cx, |editor, window, cx| {
            editor.delete_selected_row(window, cx).unwrap()
        });
        assert_eq!(shown(&editor, cx), ["a", "b"]);
    }

    /// Shows the rows with a "b", highlights the row at `selected` and types "z" over the row at
    /// `edited`, which takes it out of the filter. Then Delete.
    fn delete_after_an_edit_under_a_filter(
        cx: &mut TestAppContext,
        selected: usize,
        edited: usize,
    ) -> Vec<String> {
        let (editor, cx) = open(cx);
        editor.update(cx, |editor, _| {
            editor.db.insert_row("things", vec![json!("ab")]).unwrap();
        });
        let view = table(&editor, cx);
        view.update_in(cx, |table, window, cx| {
            table.delegate_mut().set_filter("b".into()).unwrap();
            table.set_selected_row(selected, cx);
            table.delegate_mut().start_edit_cell(edited, 1, window, cx);
            let input = table.delegate().state.edit_input.clone().expect("an edit");
            input.update(cx, |input, cx| input.set_value("z", window, cx));
        });
        cx.run_until_parked();
        editor.update_in(cx, |editor, window, cx| {
            editor.delete_selected_row(window, cx).unwrap()
        });
        cx.run_until_parked();
        shown(&editor, cx)
    }

    #[gpui::test]
    fn delete_follows_the_highlighted_row_through_a_filtered_edit(cx: &mut TestAppContext) {
        assert_eq!(delete_after_an_edit_under_a_filter(cx, 1, 0), ["a", "z"]);
    }

    #[gpui::test]
    fn delete_takes_no_row_once_an_edit_filters_the_highlighted_one_out(cx: &mut TestAppContext) {
        assert_eq!(delete_after_an_edit_under_a_filter(cx, 0, 0), ["ab"]);
    }

    #[gpui::test]
    fn the_keys_act_on_the_text_of_a_cell_and_then_on_the_table(cx: &mut TestAppContext) {
        let (editor, cx) = open(cx);
        let view = table(&editor, cx);
        view.update_in(cx, |table, window, cx| {
            table.delegate_mut().start_edit_cell(1, 1, window, cx);
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_input("xy");
        cx.simulate_keystrokes("secondary-z");
        cx.simulate_input("z");
        assert_eq!(shown(&editor, cx), ["a", "b"], "nothing is written yet");
        // The simulated key would type a line break too, which no keyboard does.
        cx.dispatch_action(ui::input::Enter { secondary: false });
        cx.run_until_parked();
        assert_eq!(shown(&editor, cx), ["a", "bz"]);
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(shown(&editor, cx), ["a", "b"]);
        cx.simulate_keystrokes("secondary-shift-z");
        assert_eq!(shown(&editor, cx), ["a", "bz"]);
    }
}
