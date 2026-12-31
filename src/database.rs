use crate::reflection::TypeSchema;
use crate::undo::{self, RowEdit};
use anyhow::{anyhow, Result};
use parking_lot::RwLock;
use plugin_editor_api::{undo::lock, SharedHistory};
use rusqlite::{params, Connection, Row, ToSql};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct CellValue {
    pub value: Value,
    pub display: String,
}

impl CellValue {
    pub fn new(value: Value) -> Self {
        let display = match &value {
            Value::Null => "NULL".to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            _ => value.to_string(),
        };

        Self { value, display }
    }

    pub fn from_row(row: &Row, idx: usize) -> Result<Self> {
        let value = row.get_ref(idx)?;

        let json_value = match value {
            rusqlite::types::ValueRef::Null => Value::Null,
            rusqlite::types::ValueRef::Integer(i) => Value::Number(i.into()),
            rusqlite::types::ValueRef::Real(f) => serde_json::Number::from_f64(f)
                .map(Value::Number)
                .unwrap_or(Value::Null),
            rusqlite::types::ValueRef::Text(t) => {
                Value::String(String::from_utf8_lossy(t).to_string())
            }
            rusqlite::types::ValueRef::Blob(b) => {
                Value::String(format!("<blob {} bytes>", b.len()))
            }
        };

        Ok(CellValue::new(json_value))
    }
}

#[derive(Debug, Clone)]
pub struct RowData {
    pub id: i64,
    pub cells: Vec<CellValue>,
}

pub struct DatabaseManager {
    pub(crate) connection: Arc<RwLock<Connection>>,
    schemas: Arc<RwLock<HashMap<String, TypeSchema>>>,
    /// The database file; `None` in memory.
    path: Option<PathBuf>,
    /// The edits of its rows, whichever view made them.
    pub(crate) history: SharedHistory<RowEdit>,
}

/// A database file read off the UI thread. A [`DatabaseManager`] shares its
/// connection between views and so stays on one thread; these parts cross.
pub struct ReadDatabase {
    connection: Connection,
    schemas: HashMap<String, TypeSchema>,
    tables: Vec<String>,
    path: PathBuf,
}

impl ReadDatabase {
    /// Open the file at `path` and discover its tables and their columns.
    pub fn read(path: PathBuf) -> Result<Self> {
        let db = DatabaseManager::new(&path)?;
        db.introspect_and_register_schemas()?;
        let tables = db.list_tables()?;
        let shared = || anyhow!("the database is still in use");
        Ok(Self {
            connection: Arc::try_unwrap(db.connection)
                .map_err(|_| shared())?
                .into_inner(),
            schemas: Arc::try_unwrap(db.schemas)
                .map_err(|_| shared())?
                .into_inner(),
            tables,
            path,
        })
    }

    /// The manager over what was read, which notes its edits in `history`,
    /// and the tables found.
    pub fn into_manager(self, history: SharedHistory<RowEdit>) -> (DatabaseManager, Vec<String>) {
        let manager = DatabaseManager {
            connection: Arc::new(RwLock::new(self.connection)),
            schemas: Arc::new(RwLock::new(self.schemas)),
            path: Some(self.path),
            history,
        };
        (manager, self.tables)
    }
}

impl DatabaseManager {
    pub fn new(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let connection = Connection::open(path.as_ref())?;

        Ok(Self {
            connection: Arc::new(RwLock::new(connection)),
            schemas: Arc::new(RwLock::new(HashMap::new())),
            path: Some(path.as_ref().to_path_buf()),
            history: Default::default(),
        })
    }

    pub fn in_memory() -> Result<Self> {
        let connection = Connection::open_in_memory()?;

        Ok(Self {
            connection: Arc::new(RwLock::new(connection)),
            schemas: Arc::new(RwLock::new(HashMap::new())),
            path: None,
            history: Default::default(),
        })
    }

    /// A change to the database: refused while a session holds this copy
    /// read-only, and sent to the others once made.
    fn write<T>(&self, change: impl FnOnce() -> Result<T>) -> Result<T> {
        match &self.path {
            Some(path) => engine_fs::sync::external_write(path, change),
            None => change(),
        }
    }

    /// A [`Self::write`] of rows, noted as one step of undo.
    fn edit<T>(
        &self,
        connection: &Connection,
        label: &'static str,
        change: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let (out, edit) = self.write(|| undo::capture(connection, label, change))?;
        if let Some(edit) = edit {
            lock(&self.history).push(edit);
        }
        Ok(out)
    }

    /// Take the last edit back, or make the last one taken back again. `false`
    /// when there is none, or what it changed was changed since. An edit that
    /// could not be written (`Err`) can be tried again.
    pub fn step(&self, forward: bool) -> Result<bool> {
        let edit = {
            let history = lock(&self.history);
            let next = if forward {
                history.redo_entries().next()
            } else {
                history.undo_entries().next_back()
            };
            next.cloned()
        };
        let Some(edit) = edit else {
            return Ok(false);
        };
        let stepped = self.write(|| edit.step(&self.connection.write(), forward))?;
        let mut history = lock(&self.history);
        if forward {
            history.redo(|_| stepped);
        } else {
            history.undo(|_| stepped);
        }
        Ok(stepped)
    }

    /// Opens the file again, for every view sharing this manager: someone else's
    /// copy may have replaced it.
    pub fn reopen(&self) -> Result<()> {
        if let Some(path) = &self.path {
            let fresh = Connection::open(path)?;
            *self.connection.write() = fresh;
        }
        Ok(())
    }

    /// Whether running `sql` changes nothing.
    pub fn is_readonly(&self, sql: &str) -> bool {
        let connection = self.connection.read();
        let readonly = connection.prepare(sql).is_ok_and(|s| s.readonly());
        readonly
    }

    pub fn register_type(&self, schema: TypeSchema) -> Result<()> {
        let create_sql = schema.to_create_table_sql();

        // Registering an existing table changes nothing, and must work on a
        // read-only copy.
        if !self.list_tables()?.contains(&schema.table_name) {
            self.write(|| {
                self.connection.write().execute(&create_sql, [])?;
                Ok(())
            })?;
        }

        {
            let mut schemas = self.schemas.write();
            schemas.insert(schema.table_name.clone(), schema);
        }

        Ok(())
    }

    pub fn get_schema(&self, table_name: &str) -> Option<TypeSchema> {
        let schemas = self.schemas.read();

        // First try exact match
        if let Some(schema) = schemas.get(table_name) {
            return Some(schema.clone());
        }

        // If no exact match, try to find a schema whose table_name matches
        // This handles cases where someone passes the type name instead of table name
        for schema in schemas.values() {
            if schema.table_name == table_name {
                return Some(schema.clone());
            }
        }

        tracing::error!(
            "No schema found for table '{}'. Available schemas: {:?}",
            table_name,
            schemas.keys().collect::<Vec<_>>()
        );
        None
    }

    pub fn list_tables(&self) -> Result<Vec<String>> {
        let conn = self.connection.read();
        let mut stmt = conn.prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
        )?;

        let tables = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;

        Ok(tables)
    }

    pub fn introspect_and_register_schemas(&self) -> Result<()> {
        let tables = self.list_tables()?;

        for table_name in tables {
            // Skip if schema already registered
            if self.get_schema(&table_name).is_some() {
                continue;
            }

            // Get table structure from SQLite
            let conn = self.connection.read();
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table_name))?;

            let columns: Vec<(String, String, bool)> = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(1)?,   // column name
                        row.get::<_, String>(2)?,   // column type
                        row.get::<_, i32>(3)? == 0, // nullable (notnull == 0 means nullable)
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            drop(stmt);
            drop(conn);

            // Create schema from introspected columns
            let mut schema = TypeSchema::new(table_name.clone());
            schema.table_name = table_name.clone(); // Override to use exact table name

            for (col_name, col_type, nullable) in columns {
                // Skip 'id' column as it's automatically added
                if col_name == "id" {
                    continue;
                }

                // Map SQLite types to our SqlType
                let sql_type = match col_type.to_uppercase().as_str() {
                    t if t.contains("INT") => crate::reflection::SqlType::Integer,
                    t if t.contains("REAL") || t.contains("FLOAT") || t.contains("DOUBLE") => {
                        crate::reflection::SqlType::Real
                    }
                    t if t.contains("TEXT") || t.contains("CHAR") || t.contains("CLOB") => {
                        crate::reflection::SqlType::Text
                    }
                    t if t.contains("BLOB") => crate::reflection::SqlType::Blob,
                    t if t.contains("BOOL") => crate::reflection::SqlType::Boolean,
                    _ => crate::reflection::SqlType::Text, // Default to Text for unknown types
                };

                schema.add_field(col_name, sql_type, nullable);
            }

            // Register the schema
            let mut schemas = self.schemas.write();
            schemas.insert(table_name.clone(), schema);
        }

        Ok(())
    }

    pub fn get_row_count(&self, table_name: &str) -> Result<usize> {
        let conn = self.connection.read();
        let count: i64 =
            conn.query_row(&format!("SELECT COUNT(*) FROM {}", table_name), [], |row| {
                row.get(0)
            })?;
        Ok(usize::try_from(count)?)
    }

    pub fn fetch_rows(
        &self,
        table_name: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<RowData>> {
        let schema = self
            .get_schema(table_name)
            .ok_or_else(|| anyhow!("Schema not found for table: {}", table_name))?;

        let conn = self.connection.read();
        let mut stmt = conn.prepare(&format!(
            "SELECT id, {} FROM {} ORDER BY id LIMIT ? OFFSET ?",
            schema
                .fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            table_name
        ))?;

        let (limit, offset) = (i64::try_from(limit)?, i64::try_from(offset)?);
        let rows = stmt.query_map(params![limit, offset], |row| {
            let id: i64 = row.get(0)?;
            let mut cells = Vec::new();

            for i in 1..=schema.fields.len() {
                cells.push(CellValue::from_row(row, i).unwrap());
            }

            Ok(RowData { id, cells })
        })?;

        let mut result = Vec::new();
        for row in rows {
            result.push(row?);
        }

        Ok(result)
    }

    pub fn insert_row(&self, table_name: &str, values: Vec<Value>) -> Result<i64> {
        let schema = self
            .get_schema(table_name)
            .ok_or_else(|| anyhow!("Schema not found for table: {}", table_name))?;

        if values.len() != schema.fields.len() {
            return Err(anyhow!(
                "Value count mismatch: expected {}, got {}",
                schema.fields.len(),
                values.len()
            ));
        }

        let placeholders = vec!["?"; values.len()].join(", ");
        let field_names = schema
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        let sql = format!(
            "INSERT INTO {} ({}) VALUES ({})",
            table_name, field_names, placeholders
        );

        let params: Vec<Box<dyn ToSql>> = values
            .iter()
            .map(|v| {
                let param: Box<dyn ToSql> = match v {
                    Value::Null => Box::new(None::<String>),
                    Value::Bool(b) => Box::new(*b as i32),
                    Value::Number(n) => {
                        if let Some(i) = n.as_i64() {
                            Box::new(i)
                        } else if let Some(f) = n.as_f64() {
                            Box::new(f)
                        } else {
                            Box::new(None::<String>)
                        }
                    }
                    Value::String(s) => Box::new(s.clone()),
                    _ => Box::new(v.to_string()),
                };
                param
            })
            .collect();

        let conn = self.connection.write();
        self.edit(&conn, "Table.Undo.AddRow", || {
            conn.execute(&sql, rusqlite::params_from_iter(params.iter()))?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// Adds a row with the values of the row `row_id`, exactly as they are.
    pub fn duplicate_row(&self, table_name: &str, row_id: i64) -> Result<()> {
        let schema = self
            .get_schema(table_name)
            .ok_or_else(|| anyhow!("Schema not found for table: {}", table_name))?;
        let fields: Vec<&str> = schema.fields.iter().map(|f| f.name.as_str()).collect();
        let fields = fields.join(", ");
        let sql = format!(
            "INSERT INTO {table_name} ({fields}) SELECT {fields} FROM {table_name} WHERE id = ?"
        );
        let conn = self.connection.write();
        self.edit(&conn, "Table.Undo.DuplicateRow", || {
            conn.execute(&sql, params![row_id])?;
            Ok(())
        })
    }

    pub fn update_cell(
        &self,
        table_name: &str,
        row_id: i64,
        field_name: &str,
        value: Value,
    ) -> Result<()> {
        let sql = format!("UPDATE {} SET {} = ? WHERE id = ?", table_name, field_name);

        let param: Box<dyn ToSql> = match value {
            Value::Null => Box::new(None::<String>),
            Value::Bool(b) => Box::new(b as i32),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Box::new(i)
                } else if let Some(f) = n.as_f64() {
                    Box::new(f)
                } else {
                    Box::new(None::<String>)
                }
            }
            Value::String(s) => Box::new(s),
            _ => Box::new(value.to_string()),
        };

        let conn = self.connection.write();
        self.edit(&conn, "Table.Undo.EditCell", || {
            conn.execute(&sql, params![&param, row_id])?;
            Ok(())
        })
    }

    pub fn delete_row(&self, table_name: &str, row_id: i64) -> Result<()> {
        let sql = format!("DELETE FROM {} WHERE id = ?", table_name);
        let conn = self.connection.write();
        self.edit(&conn, "Table.Undo.DeleteRow", || {
            conn.execute(&sql, params![row_id])?;
            Ok(())
        })
    }

    pub fn execute_query(&self, sql: &str) -> Result<Vec<Vec<CellValue>>> {
        let conn = self.connection.read();
        let mut stmt = conn.prepare(sql)?;
        let column_count = stmt.column_count();
        if stmt.readonly() {
            collect(&mut stmt, column_count)
        } else if undo::changes_rows(sql) {
            self.edit(&conn, "Table.Undo.RunSql", || {
                collect(&mut stmt, column_count)
            })
        } else {
            self.write(|| collect(&mut stmt, column_count))
        }
    }

    pub fn get_foreign_key_options(&self, table_name: &str) -> Result<Vec<(i64, String)>> {
        let conn = self.connection.read();
        let mut stmt = conn.prepare(&format!("SELECT id, * FROM {} ORDER BY id", table_name))?;

        let column_count = stmt.column_count();
        let rows = stmt.query_map([], |row| {
            let id: i64 = row.get(0)?;
            let mut display_parts = Vec::new();

            for i in 1..column_count {
                if let Ok(value) = CellValue::from_row(row, i) {
                    if value.display != "NULL" {
                        display_parts.push(value.display);
                        if display_parts.len() >= 3 {
                            break;
                        }
                    }
                }
            }

            let display = if display_parts.is_empty() {
                format!("ID: {}", id)
            } else {
                display_parts.join(" - ")
            };

            Ok((id, display))
        })?;

        let mut result = Vec::new();
        for row in rows {
            result.push(row?);
        }

        Ok(result)
    }
}

fn collect(stmt: &mut rusqlite::Statement<'_>, column_count: usize) -> Result<Vec<Vec<CellValue>>> {
    let rows = stmt.query_map([], |row| {
        let mut cells = Vec::new();
        for i in 0..column_count {
            cells.push(CellValue::from_row(row, i).unwrap());
        }
        Ok(cells)
    })?;

    let mut result = Vec::new();
    for row in rows {
        result.push(row?);
    }

    Ok(result)
}

impl Clone for DatabaseManager {
    fn clone(&self) -> Self {
        Self {
            connection: self.connection.clone(),
            schemas: self.schemas.clone(),
            path: self.path.clone(),
            history: self.history.clone(),
        }
    }
}

#[cfg(test)]
mod read_tests {
    use super::*;

    #[test]
    fn a_database_read_on_another_thread_keeps_its_tables_and_schemas() {
        let path = std::env::temp_dir().join(format!("table_read_{}.db", uuid::Uuid::new_v4()));
        Connection::open(&path)
            .unwrap()
            .execute(
                "CREATE TABLE things (id INTEGER PRIMARY KEY, name TEXT)",
                [],
            )
            .unwrap();
        let file = path.clone();
        let read = std::thread::spawn(move || ReadDatabase::read(file))
            .join()
            .unwrap()
            .unwrap();
        let (db, tables) = read.into_manager(Default::default());
        assert_eq!(tables, ["things"]);
        assert!(db.get_schema("things").is_some());
        drop(db);
        let _ = std::fs::remove_file(path);
    }
}
