use crate::{query_editor::QueryEditorView, table_view::DataTableView};
use gpui::*;
use rust_i18n::t;
use ui::{
    dock::{Panel, PanelEvent},
    table::Table,
    v_flex, ActiveTheme,
};

/// Table Panel - wraps a single table view
pub struct TablePanelWrapper {
    table_name: String,
    table_view: Entity<Table<DataTableView>>,
    focus_handle: FocusHandle,
}

impl TablePanelWrapper {
    pub fn new(
        table_name: String,
        table_view: Entity<Table<DataTableView>>,
        cx: &mut Context<Self>,
    ) -> Self {
        // Closing this tab ends the edit: the table stays open in the editor,
        // and would keep a value the close said was lost.
        cx.on_release(|this: &mut Self, cx| {
            this.table_view
                .update(cx, |table, cx| table.delegate_mut().finish_edit(cx))
        })
        .detach();
        Self {
            table_name,
            table_view,
            focus_handle: cx.focus_handle(),
        }
    }
}

impl EventEmitter<PanelEvent> for TablePanelWrapper {}

impl Render for TablePanelWrapper {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.table_view.clone())
    }
}

impl Focusable for TablePanelWrapper {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for TablePanelWrapper {
    fn panel_name(&self) -> &'static str {
        "table"
    }

    fn title(&self, _window: &Window, _cx: &App) -> AnyElement {
        self.table_name.clone().into_any_element()
    }

    fn tab_name(&self, _cx: &App) -> Option<SharedString> {
        Some(self.table_name.clone().into())
    }

    fn tab_unsaved(&self, cx: &App) -> bool {
        self.table_view.read(cx).delegate().has_rejected_edit(cx)
    }

    fn dump(&self, _cx: &App) -> ui::dock::PanelState {
        ui::dock::PanelState {
            panel_name: self.panel_name().to_string(),
            ..Default::default()
        }
    }
}

/// Query Panel - wraps a query editor view
pub struct QueryPanelWrapper {
    number: usize,
    query_view: Entity<QueryEditorView>,
    focus_handle: FocusHandle,
}

impl QueryPanelWrapper {
    pub fn new(number: usize, query_view: Entity<QueryEditorView>, cx: &mut Context<Self>) -> Self {
        Self {
            number,
            query_view,
            focus_handle: cx.focus_handle(),
        }
    }
}

impl EventEmitter<PanelEvent> for QueryPanelWrapper {}

impl Render for QueryPanelWrapper {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.query_view.clone())
    }
}

impl Focusable for QueryPanelWrapper {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for QueryPanelWrapper {
    fn panel_name(&self) -> &'static str {
        "query"
    }

    fn title(&self, _window: &Window, _cx: &App) -> AnyElement {
        t!("Table.Panel.Query", number = self.number)
            .to_string()
            .into_any_element()
    }

    fn dump(&self, _cx: &App) -> ui::dock::PanelState {
        ui::dock::PanelState {
            panel_name: self.panel_name().to_string(),
            ..Default::default()
        }
    }
}

/// Welcome Panel - shown when no tables/queries are open
pub struct WelcomePanelWrapper {
    focus_handle: FocusHandle,
}

impl WelcomePanelWrapper {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
        }
    }
}

impl EventEmitter<PanelEvent> for WelcomePanelWrapper {}

impl Render for WelcomePanelWrapper {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .child(
                div()
                    .text_xl()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(cx.theme().foreground)
                    .child(t!("Table.Welcome.Heading").to_string()),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("Table.Welcome.Hint").to_string()),
            )
    }
}

impl Focusable for WelcomePanelWrapper {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for WelcomePanelWrapper {
    fn panel_name(&self) -> &'static str {
        "welcome"
    }

    fn title(&self, _window: &Window, _cx: &App) -> AnyElement {
        t!("Table.Panel.Welcome").to_string().into_any_element()
    }

    fn dump(&self, _cx: &App) -> ui::dock::PanelState {
        ui::dock::PanelState {
            panel_name: self.panel_name().to_string(),
            ..Default::default()
        }
    }
}
