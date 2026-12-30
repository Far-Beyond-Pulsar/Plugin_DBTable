//! # Table Editor Plugin
//!
//! This plugin provides a professional database table editor for SQLite databases.
//! It supports .db, .sqlite, and .sqlite3 files with a multi-panel interface.
//!
//! ## File Types
//!
//! - **SQLite Database** (.db, .sqlite, .sqlite3)
//!   - Contains SQLite database files
//!   - Supports viewing and editing tables
//!
//! ## Editors
//!
//! - **Table Editor**: Multi-panel editor with table browser, query editor, and data view

rust_i18n::i18n!("locales", fallback = "en");

use gpui::*;
use plugin_editor_api::*;
use std::sync::Arc;

// Table Editor modules
pub mod cell_editors;
pub mod database;
pub mod editor;
pub mod query_editor;
pub mod reflection;
pub mod table_view;
pub mod undo;
mod workspace_panels;

// Re-export main types
pub use database::DatabaseManager;
pub use editor::DataTableEditor;
pub use reflection::TypeSchema;
pub use workspace_panels::*;

/// The Table Editor Plugin
#[derive(Default)]
pub struct TableEditorPlugin;

impl EditorPlugin for TableEditorPlugin {
    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            id: PluginId::new("com.pulsar.table-editor"),
            name: "Table Editor".into(),
            version: "0.1.0".into(),
            author: "Pulsar Team".into(),
            description: "Professional database table editor for SQLite databases".to_string(),
        }
    }

    fn file_types(&self) -> Vec<FileTypeDefinition> {
        vec![
            FileTypeDefinition {
                id: FileTypeId::new("database"),
                extension: "db".to_string(),
                display_name: rust_i18n::t!("Table.FileType.Database", extension = ".db")
                    .to_string(),
                icon: ui::IconName::Database,
                color: gpui::rgb(0x4CAF50).into(),
                structure: FileStructure::Standalone,
                default_content: serde_json::Value::Null,
                creation_directory: None,
                cook: plugin_editor_api::file_types::copy_file_for_cook,
                categories: vec!["Data".to_string(), "SQLite".to_string()],
            },
            FileTypeDefinition {
                id: FileTypeId::new("sqlite"),
                extension: "sqlite".to_string(),
                display_name: rust_i18n::t!("Table.FileType.Database", extension = ".sqlite")
                    .to_string(),
                icon: ui::IconName::Database,
                color: gpui::rgb(0x4CAF50).into(),
                structure: FileStructure::Standalone,
                default_content: serde_json::Value::Null,
                creation_directory: None,
                cook: plugin_editor_api::file_types::copy_file_for_cook,
                categories: vec!["Data".to_string(), "SQLite".to_string()],
            },
            FileTypeDefinition {
                id: FileTypeId::new("sqlite3"),
                extension: "sqlite3".to_string(),
                display_name: rust_i18n::t!("Table.FileType.Database", extension = ".sqlite3")
                    .to_string(),
                icon: ui::IconName::Database,
                color: gpui::rgb(0x4CAF50).into(),
                structure: FileStructure::Standalone,
                default_content: serde_json::Value::Null,
                creation_directory: None,
                cook: plugin_editor_api::file_types::copy_file_for_cook,
                categories: vec!["Data".to_string(), "SQLite".to_string()],
            },
        ]
    }

    fn editors(&self) -> Vec<EditorMetadata> {
        vec![EditorMetadata {
            id: EditorId::new("table-editor"),
            display_name: rust_i18n::t!("Table.Title").to_string(),
            supported_file_types: vec![
                FileTypeId::new("database"),
                FileTypeId::new("sqlite"),
                FileTypeId::new("sqlite3"),
            ],
        }]
    }

    fn on_load(&mut self) {
        log::info!("Table Editor Plugin loaded");
    }
}

impl EditorPluginEditor for TableEditorPlugin {
    fn register_editors(&'static self, registry: &mut EditorFactoryRegistry) {
        registry.register_fn(EditorId::new("table-editor"), |file_path, window, cx| {
            let panel = cx.new(|cx| DataTableEditor::open_database(file_path.clone(), window, cx));

            let panel_arc: Arc<dyn ui::dock::PanelView> = Arc::new(panel);

            log::info!("Created table editor for {:?}", file_path);
            Ok(panel_arc)
        });
    }
}

impl EditorPluginStatusbar for TableEditorPlugin {}
impl EditorPluginAi for TableEditorPlugin {}
impl EditorPluginComponents for TableEditorPlugin {
    fn component_definitions(&self) -> Vec<ComponentDefinition> {
        Vec::new()
    }
}
// This plugin's descriptor (`pulsar-plugin.toml`): linking the crate installs it.
pulsar_plugins::installed!("pulsar-plugin.toml", build);

/// Everything the plugin registers (the editor provider).
pub fn build(p: &mut pulsar_plugins::PluginBuilder) {
    // Text registered in English, translated where shown (`locales/`).
    pulsar_plugins::translations!(p);
    // The icon the editor shows beside this plugin (Extensions window).
    p.add(pulsar_plugins::PluginIcon {
        origin: p.origin(),
        format: pulsar_plugins::IconFormat::Png,
        bytes: include_bytes!("../icon.png"),
    });
    examples::build(p);
    builtin_provider::build(p);
}

/// The plugin's editor provider, registered by `build` (origin-gated).
mod builtin_provider;
mod examples;

// The plugin as a library of its own, loaded by the editor from `plugins/editor`
// (`cargo build -p <this package> --release --features dll`).
#[cfg(feature = "dll")]
plugin_editor_api::export_library_plugin!();
