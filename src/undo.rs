//! Undo entries for a database: the rows an edit changed, before and after.
//!
//! SQLite itself says which rows those are. While an edit runs, temporary
//! triggers note every row that is about to change, in every table, so rows
//! that go with a deleted one (`ON DELETE CASCADE`) and rows that the
//! database's own triggers write come back with it. Each value is kept as the
//! SQL that writes it again exactly, blobs included.
//!
//! Others may edit the same database in a session, so a step first checks that
//! what it changes is still as the edit left it.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use rusqlite::{config::DbConfig, Connection, ErrorCode, OptionalExtension as _};

/// Between the values of a row in the log. No value's SQL has it: text is
/// written as the hexadecimal of its bytes.
const SEPARATOR: char = '|';

/// One undoable edit of the database.
#[derive(Clone)]
pub struct RowEdit {
    /// A key of the locale files, translated when shown.
    label: &'static str,
    rows: Arc<[RowChange]>,
}

struct RowChange {
    table: Arc<TableColumns>,
    /// The values of the columns that identify the row.
    key: Vec<String>,
    /// The row's values, or `None` where there is no row.
    before: Option<Vec<String>>,
    after: Option<Vec<String>>,
}

#[derive(PartialEq)]
struct TableColumns {
    name: String,
    /// Without generated columns: they cannot be written.
    columns: Vec<String>,
    /// Which of `columns` identify a row.
    key: Vec<usize>,
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl TableColumns {
    fn of(conn: &Connection, name: &str) -> Result<Self> {
        let mut info = conn.prepare(&format!("PRAGMA main.table_info({})", quoted(name)))?;
        let found = info
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, i64>(5)? > 0))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut key: Vec<usize> = (0..found.len()).filter(|&at| found[at].1).collect();
        let mut columns: Vec<String> = found.into_iter().map(|(column, _)| column).collect();
        if key.is_empty() {
            columns.insert(0, "rowid".to_owned());
            key.push(0);
        }
        Ok(Self {
            name: name.to_owned(),
            columns,
            key,
        })
    }

    /// The SQL for the values of the columns `at` of a row, as one text.
    /// `row` is what to call the row: `OLD.`, `NEW.` or nothing.
    fn values(&self, row: &str, at: impl Iterator<Item = usize>) -> String {
        at.map(|at| {
            let column = format!("{row}{}", quoted(&self.columns[at]));
            format!(
                "CASE typeof({column}) WHEN 'text' \
                 THEN 'CAST(x''' || hex({column}) || ''' AS TEXT)' ELSE quote({column}) END"
            )
        })
        .collect::<Vec<_>>()
        .join(&format!(" || '{SEPARATOR}' || "))
    }

    fn row(&self, row: &str) -> String {
        self.values(row, 0..self.columns.len())
    }

    fn key(&self, row: &str) -> String {
        self.values(row, self.key.iter().copied())
    }

    /// The triggers that note the rows of this table, the `index`th.
    fn triggers(&self, index: usize) -> String {
        let on = format!("ON main.{}", quoted(&self.name));
        let (old, new) = (self.key("OLD."), self.key("NEW."));
        let row = self.row("OLD.");
        format!(
            "CREATE TEMP TRIGGER pulsar_undo_insert_{index} AFTER INSERT {on} BEGIN
                 INSERT INTO pulsar_undo_log VALUES ({index}, {new}, 'insert', NULL);
             END;
             CREATE TEMP TRIGGER pulsar_undo_delete_{index} BEFORE DELETE {on} BEGIN
                 INSERT INTO pulsar_undo_log VALUES ({index}, {old}, 'delete', {row});
             END;
             CREATE TEMP TRIGGER pulsar_undo_update_{index} BEFORE UPDATE {on} BEGIN
                 INSERT INTO pulsar_undo_log
                     SELECT {index}, {old}, iif({old} = {new}, 'update', 'delete'), {row};
                 INSERT INTO pulsar_undo_log
                     SELECT {index}, {new}, 'insert', NULL WHERE {old} <> {new};
             END;"
        )
    }

    fn matching(&self, key: &[String]) -> String {
        let is =
            |(&at, value): (&usize, &String)| format!("{} IS {value}", quoted(&self.columns[at]));
        let tests: Vec<String> = self.key.iter().zip(key).map(is).collect();
        format!("main.{} WHERE {}", quoted(&self.name), tests.join(" AND "))
    }

    /// The row as it is now.
    fn read(&self, conn: &Connection, key: &[String]) -> Result<Option<Vec<String>>> {
        let sql = format!("SELECT {} FROM {}", self.row(""), self.matching(key));
        let row: Option<String> = conn.query_row(&sql, [], |row| row.get(0)).optional()?;
        Ok(row.as_deref().map(split))
    }

    fn insert(&self, conn: &Connection, values: &[String]) -> Result<()> {
        let columns: Vec<String> = self.columns.iter().map(|column| quoted(column)).collect();
        conn.execute(
            &format!(
                "INSERT OR ABORT INTO main.{} ({}) VALUES ({})",
                quoted(&self.name),
                columns.join(", "),
                values.join(", ")
            ),
            [],
        )?;
        Ok(())
    }
}

fn split(row: &str) -> Vec<String> {
    row.split(SEPARATOR).map(str::to_owned).collect()
}

/// Run `work` as a whole: what it wrote goes again when it fails or answers
/// `false` to `keep`. Works inside a transaction that a query left open.
fn atomic<T>(
    conn: &Connection,
    work: impl FnOnce() -> Result<T>,
    keep: impl FnOnce(&T) -> bool,
) -> Result<T> {
    conn.execute_batch("SAVEPOINT pulsar_undo")?;
    let result = work();
    let end = if result.as_ref().is_ok_and(keep) {
        "RELEASE pulsar_undo"
    } else {
        "ROLLBACK TO pulsar_undo; RELEASE pulsar_undo"
    };
    match conn.execute_batch(end) {
        Ok(()) => result,
        Err(error) => {
            // A deferred constraint fails here and leaves the savepoint open.
            let _ = conn.execute_batch("ROLLBACK TO pulsar_undo; RELEASE pulsar_undo");
            Err(result.err().unwrap_or_else(|| error.into()))
        }
    }
}

/// Make `change`, and say which rows it changed. An edit is made even where its
/// rows cannot be noted; it then has none.
pub(crate) fn capture<T>(
    conn: &Connection,
    label: &'static str,
    change: impl FnOnce() -> Result<T>,
) -> Result<(T, Option<RowEdit>)> {
    let work = || {
        let tables = match atomic(conn, || watch(conn), |_| true) {
            Ok(tables) => tables,
            Err(error) => {
                tracing::warn!("table editor: this edit cannot be undone: {error}");
                return Ok((change()?, None));
            }
        };
        let out = change()?;
        let rows = noted(conn, &tables)?;
        unwatch(conn, tables.len())?;
        let edit = (!rows.is_empty()).then(|| RowEdit {
            label,
            rows: rows.into(),
        });
        Ok((out, edit))
    };
    // A row that `OR REPLACE` puts another in place of is noted only with
    // recursive triggers. They would change what the database's own triggers do.
    let own_triggers: i64 = conn.query_row(
        "SELECT count(*) FROM main.sqlite_master WHERE type = 'trigger'",
        [],
        |row| row.get(0),
    )?;
    let recursive: bool = conn.pragma_query_value(None, "recursive_triggers", |row| row.get(0))?;
    if own_triggers > 0 || recursive {
        return atomic(conn, work, |_| true);
    }
    conn.pragma_update(None, "recursive_triggers", true)?;
    let result = atomic(conn, work, |_| true);
    conn.pragma_update(None, "recursive_triggers", false)?;
    result
}

fn watch(conn: &Connection) -> Result<Vec<Arc<TableColumns>>> {
    let names = conn
        .prepare(
            "SELECT name FROM pragma_table_list
             WHERE schema = 'main' AND type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let mut sql = "CREATE TEMP TABLE pulsar_undo_log (at_table, key, what, old);".to_owned();
    let mut tables = Vec::new();
    for name in names {
        let table = TableColumns::of(conn, &name)?;
        sql += &table.triggers(tables.len());
        tables.push(Arc::new(table));
    }
    conn.execute_batch(&sql)?;
    Ok(tables)
}

fn unwatch(conn: &Connection, tables: usize) -> Result<()> {
    let mut sql = String::new();
    for index in 0..tables {
        for what in ["insert", "delete", "update"] {
            sql += &format!("DROP TRIGGER temp.pulsar_undo_{what}_{index};");
        }
    }
    conn.execute_batch(&(sql + "DROP TABLE temp.pulsar_undo_log;"))?;
    Ok(())
}

/// The rows in the log, each once: as it was first, and as it is now.
fn noted(conn: &Connection, tables: &[Arc<TableColumns>]) -> Result<Vec<RowChange>> {
    struct Noted {
        old: Option<String>,
        inserted: bool,
        deleted: bool,
    }
    let mut order: Vec<((i64, String), Noted)> = Vec::new();
    let mut places: HashMap<(i64, String), usize> = HashMap::new();
    let mut log = conn.prepare("SELECT * FROM temp.pulsar_undo_log ORDER BY rowid")?;
    let mut entries = log.query([])?;
    while let Some(entry) = entries.next()? {
        let row: (i64, String) = (entry.get(0)?, entry.get(1)?);
        let what: String = entry.get(2)?;
        let place = match places.get(&row) {
            Some(place) => *place,
            None => {
                let noted = Noted {
                    old: entry.get(3)?,
                    inserted: false,
                    deleted: false,
                };
                places.insert(row.clone(), order.len());
                order.push((row, noted));
                order.len() - 1
            }
        };
        let noted = &mut order[place].1;
        noted.inserted |= what == "insert";
        noted.deleted |= what == "delete";
    }
    let mut rows = Vec::new();
    for ((table, key), noted) in order {
        // The number that `watch` gave the table's triggers.
        let table = usize::try_from(table)?;
        let table = tables[table].clone();
        let key = split(&key);
        // The database's own trigger may have changed a new row before the
        // log heard of it: what that found is not what was there at first.
        let new = noted.inserted && !noted.deleted;
        let before = noted.old.filter(|_| !new).as_deref().map(split);
        let after = table.read(conn, &key)?;
        if before != after {
            rows.push(RowChange {
                table,
                key,
                before,
                after,
            });
        }
    }
    Ok(rows)
}

impl RowEdit {
    /// Takes the edit back, or makes it again when `forward`. `false`, with
    /// nothing changed, when it no longer can: what it changed was changed
    /// since, or other rows now need it to stay.
    pub(crate) fn step(&self, conn: &Connection, forward: bool) -> Result<bool> {
        // The edit has every row that keys and triggers changed with it, so
        // they must not act again. A search index is the exception: its own
        // tables are not in the edit, and triggers keep it up to date.
        let search: i64 = conn.query_row(
            "SELECT count(*) FROM pragma_table_list WHERE schema = 'main' AND type = 'virtual'",
            [],
            |row| row.get(0),
        )?;
        let (keys, triggers) = (
            DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY,
            DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
        );
        let (had_keys, had_triggers) = (conn.db_config(keys)?, conn.db_config(triggers)?);
        conn.set_db_config(keys, false)?;
        conn.set_db_config(triggers, had_triggers && search > 0)?;
        let stepped = atomic(conn, || self.put(conn, forward), |stepped| *stepped);
        conn.set_db_config(keys, had_keys)?;
        conn.set_db_config(triggers, had_triggers)?;
        match stepped {
            // Another row has the value that must be unique.
            Err(error)
                if error
                    .downcast_ref::<rusqlite::Error>()
                    .and_then(rusqlite::Error::sqlite_error_code)
                    == Some(ErrorCode::ConstraintViolation) =>
            {
                Ok(false)
            }
            other => other,
        }
    }

    fn put(&self, conn: &Connection, forward: bool) -> Result<bool> {
        let mut checked: Vec<&Arc<TableColumns>> = Vec::new();
        for row in self.rows.iter() {
            if !checked.iter().any(|table| Arc::ptr_eq(table, &row.table)) {
                if TableColumns::of(conn, &row.table.name)? != *row.table {
                    return Ok(false);
                }
                checked.push(&row.table);
            }
        }
        let dangling = dangling(conn);
        let mut put = Vec::new();
        for row in self.rows.iter() {
            let (from, to) = if forward {
                (&row.before, &row.after)
            } else {
                (&row.after, &row.before)
            };
            let now = row.table.read(conn, &row.key)?;
            let next = match (from, to, now) {
                (Some(from), Some(to), Some(mut now)) => {
                    for ((now, from), to) in now.iter_mut().zip(from).zip(to) {
                        if from != to {
                            if now != from {
                                return Ok(false);
                            }
                            now.clone_from(to);
                        }
                    }
                    Some(now)
                }
                (Some(from), None, Some(now)) if now == *from => None,
                (None, Some(to), None) => Some(to.clone()),
                _ => return Ok(false),
            };
            put.push((row, next));
        }
        // Every old row first: a unique value may go from one to another.
        for (row, _) in &put {
            conn.execute(&format!("DELETE FROM {}", row.table.matching(&row.key)), [])?;
        }
        for (row, next) in &put {
            if let Some(values) = next {
                row.table.insert(conn, values)?;
            }
        }
        Ok(self::dangling(conn) <= dangling)
    }
}

/// How many rows refer to one that is not there. `None` when a key of the
/// database is declared in a way that cannot be checked.
fn dangling(conn: &Connection) -> Option<i64> {
    conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
        row.get(0)
    })
    .ok()
}

impl plugin_editor_api::UndoEntry for RowEdit {
    fn label(&self) -> String {
        rust_i18n::t!(self.label).into_owned()
    }

    fn bytes(&self) -> usize {
        let held = |values: &[String]| values.iter().map(String::len).sum::<usize>();
        self.rows
            .iter()
            .map(|row| {
                let sides = row.before.iter().chain(&row.after);
                size_of::<RowChange>()
                    + held(&row.key)
                    + sides.map(|side| held(side)).sum::<usize>()
            })
            .sum()
    }
}

/// Whether `sql` changes rows and nothing else, so that it can be undone.
/// Changes of the tables themselves and transactions cannot.
pub(crate) fn changes_rows(sql: &str) -> bool {
    let mut rest = sql.trim_start();
    loop {
        let comment = if rest.starts_with("--") {
            rest.split_once('\n')
        } else if rest.starts_with("/*") {
            rest.split_once("*/")
        } else {
            break;
        };
        rest = comment.map_or("", |(_, after)| after.trim_start());
    }
    let word: String = rest.chars().take_while(char::is_ascii_alphabetic).collect();
    ["INSERT", "UPDATE", "DELETE", "REPLACE", "WITH"]
        .iter()
        .any(|verb| word.eq_ignore_ascii_case(verb))
}

#[cfg(test)]
mod tests {
    use super::changes_rows;
    use crate::DatabaseManager;
    use plugin_editor_api::undo::lock;
    use serde_json::json;

    /// A database with `schema`, and nothing to undo.
    fn database(schema: &[&str]) -> DatabaseManager {
        let db = DatabaseManager::in_memory().unwrap();
        for sql in schema {
            db.execute_query(sql).unwrap();
        }
        db.introspect_and_register_schemas().unwrap();
        lock(&db.history).clear();
        db
    }

    /// Everything in `tables`, exactly.
    fn all(db: &DatabaseManager, tables: &[&str]) -> Vec<String> {
        let mut out = Vec::new();
        for name in tables {
            let conn = db.connection.read();
            let table = super::TableColumns::of(&conn, name).unwrap();
            let sql = format!("SELECT {} FROM \"{name}\" ORDER BY 1", table.row(""));
            let mut rows = conn.prepare(&sql).unwrap();
            let rows = rows.query_map([], |row| row.get::<_, String>(0)).unwrap();
            out.extend(rows.map(|row| format!("{name}: {}", row.unwrap())));
        }
        out
    }

    /// Makes `edit`, and checks that Undo and Redo go to what was there before
    /// and after it.
    fn there_and_back(db: &DatabaseManager, tables: &[&str], edit: impl FnOnce(&DatabaseManager)) {
        let before = all(db, tables);
        edit(db);
        let after = all(db, tables);
        assert_ne!(before, after);
        for _ in 0..2 {
            assert!(db.step(false).unwrap());
            assert_eq!(all(db, tables), before);
            assert!(db.step(true).unwrap());
            assert_eq!(all(db, tables), after);
        }
    }

    const THINGS: &[&str] = &[
        "CREATE TABLE things (id INTEGER PRIMARY KEY, name TEXT, weight REAL, icon BLOB)",
        "INSERT INTO things VALUES (1, 'a|b''c' || char(0) || 'é', 0.1, x'00ff7c')",
        "INSERT INTO things VALUES (2, NULL, 1e300, NULL)",
        "INSERT INTO things VALUES (3, '', -3, 'text in a blob')",
    ];

    #[test]
    fn a_deleted_row_comes_back_exactly() {
        for id in 1..=3 {
            there_and_back(&database(THINGS), &["things"], |db| {
                db.delete_row("things", id).unwrap()
            });
        }
    }

    #[test]
    fn added_and_duplicated_rows_and_edited_cells_are_steps() {
        let db = database(THINGS);
        let start = all(&db, &["things"]);
        there_and_back(&db, &["things"], |db| {
            let values = vec![json!("new"), json!(2.5), json!(null)];
            assert_eq!(db.insert_row("things", values).unwrap(), 4);
        });
        there_and_back(&db, &["things"], |db| {
            db.duplicate_row("things", 1).unwrap();
            let rows = all(db, &["things"]);
            assert!(rows[4].ends_with(rows[0].split_once('|').unwrap().1));
        });
        there_and_back(&db, &["things"], |db| {
            db.update_cell("things", 2, "name", json!("b")).unwrap()
        });
        while lock(&db.history).can_undo() {
            assert!(db.step(false).unwrap());
        }
        assert_eq!(all(&db, &["things"]), start);
    }

    #[test]
    fn rows_that_went_with_a_deleted_one_come_back() {
        let db = database(&[
            "CREATE TABLE chests (id INTEGER PRIMARY KEY, name TEXT)",
            "CREATE TABLE items (id INTEGER PRIMARY KEY,
                chest INTEGER REFERENCES chests ON DELETE CASCADE)",
            "CREATE TABLE keys (id INTEGER PRIMARY KEY,
                chest INTEGER REFERENCES chests ON DELETE SET NULL)",
            "INSERT INTO chests VALUES (1, 'gold'), (2, 'wood')",
            "INSERT INTO items VALUES (1, 1), (2, 1), (3, 2)",
            "INSERT INTO keys VALUES (1, 1)",
        ]);
        there_and_back(&db, &["chests", "items", "keys"], |db| {
            db.delete_row("chests", 1).unwrap();
            assert_eq!(db.get_row_count("items").unwrap(), 1);
        });
        assert!(db.step(false).unwrap());
        assert!(
            db.insert_row("items", vec![json!(9)]).is_err(),
            "keys are checked again after a step"
        );
    }

    #[test]
    fn what_the_databases_triggers_write_goes_back_too() {
        let db = database(&[
            "CREATE TABLE things (id INTEGER PRIMARY KEY, name TEXT, edits INTEGER DEFAULT 0)",
            "CREATE TABLE log (what TEXT)",
            "CREATE TRIGGER named AFTER INSERT ON things BEGIN
                UPDATE things SET name = 'made ' || NEW.id WHERE id = NEW.id; END",
            "CREATE TRIGGER counted AFTER UPDATE OF name ON things BEGIN
                UPDATE things SET edits = edits + 1 WHERE id = NEW.id;
                INSERT INTO log VALUES ('edit'); END",
            "INSERT INTO things (name) VALUES ('a')",
        ]);
        there_and_back(&db, &["things", "log"], |db| {
            db.insert_row("things", vec![json!("b"), json!(0)]).unwrap();
        });
        there_and_back(&db, &["things", "log"], |db| {
            db.update_cell("things", 1, "name", json!("c")).unwrap()
        });
    }

    #[test]
    fn a_search_index_follows() {
        let db = database(&[
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)",
            "CREATE VIRTUAL TABLE found USING fts5(body, content='notes', content_rowid='id')",
            "CREATE TRIGGER found_new AFTER INSERT ON notes BEGIN
                INSERT INTO found(rowid, body) VALUES (NEW.id, NEW.body); END",
            "CREATE TRIGGER found_old AFTER DELETE ON notes BEGIN
                INSERT INTO found(found, rowid, body) VALUES ('delete', OLD.id, OLD.body); END",
            "INSERT INTO notes VALUES (1, 'red door'), (2, 'blue door')",
        ]);
        let hits = |word: &str| {
            let sql = format!("SELECT rowid FROM found WHERE found MATCH '{word}'");
            db.execute_query(&sql).unwrap().len()
        };
        db.delete_row("notes", 1).unwrap();
        assert_eq!((hits("red"), hits("door")), (0, 1));
        assert!(db.step(false).unwrap());
        assert_eq!((hits("red"), hits("door")), (1, 2));
        assert!(db.step(true).unwrap());
        assert_eq!((hits("red"), hits("door")), (0, 1));
    }

    #[test]
    fn a_query_that_changes_rows_is_a_step() {
        let run = |sql: &'static str| {
            move |db: &DatabaseManager| {
                db.execute_query(sql).unwrap();
            }
        };
        let db = database(THINGS);
        there_and_back(&db, &["things"], run("DELETE FROM things"));
        let db = database(THINGS);
        let shift = "UPDATE things SET id = id + 10, name = 'x'";
        there_and_back(&db, &["things"], run(shift));
        let replace = "INSERT OR REPLACE INTO things (id, name) VALUES (11, 'y')";
        there_and_back(&db, &["things"], run(replace));

        // Tables whose rows have no `id` of their own.
        let db = database(&[
            "CREATE TABLE loose (name TEXT)",
            "CREATE TABLE pairs (a TEXT, b INTEGER, n INTEGER AS (b * 2), PRIMARY KEY (a, b)) WITHOUT ROWID",
            "INSERT INTO loose VALUES ('same'), ('same')",
            "INSERT INTO pairs VALUES ('p', 1), ('p', 2)",
        ]);
        there_and_back(&db, &["loose"], run("DELETE FROM loose WHERE rowid = 1"));
        there_and_back(
            &db,
            &["pairs"],
            run("UPDATE pairs SET b = b + 5 WHERE b = 2"),
        );

        // Not steps, and they still run.
        let steps = lock(&db.history).len();
        for sql in [
            "CREATE TABLE more (id INTEGER)",
            "BEGIN",
            "COMMIT",
            "SELECT 1",
        ] {
            db.execute_query(sql).unwrap();
        }
        assert_eq!(lock(&db.history).len(), steps);
    }

    #[test]
    fn a_step_never_overwrites_what_changed_since() {
        let db = database(THINGS);
        let theirs = |sql: &str| {
            db.connection.write().execute_batch(sql).unwrap();
        };
        let name = |id: i64| {
            let rows = db.fetch_rows("things", 0, 10).unwrap();
            let row = rows.into_iter().find(|row| row.id == id).unwrap();
            (row.cells[0].display.clone(), row.cells[1].display.clone())
        };
        // Another cell of the row: both changes stay.
        db.update_cell("things", 2, "name", json!("mine")).unwrap();
        theirs("UPDATE things SET weight = 7 WHERE id = 2");
        assert!(db.step(false).unwrap());
        assert_eq!(name(2), ("NULL".into(), "7.0".into()));
        // The same cell, then a row in the place of the deleted one.
        assert!(db.step(true).unwrap());
        theirs("UPDATE things SET name = 'theirs' WHERE id = 2");
        assert!(!db.step(false).unwrap());
        assert_eq!(name(2).0, "theirs");
        db.delete_row("things", 3).unwrap();
        theirs("INSERT INTO things (id, name) VALUES (3, 'theirs')");
        assert!(!db.step(false).unwrap());
        assert_eq!(name(3).0, "theirs");
        // The table went.
        db.delete_row("things", 1).unwrap();
        theirs("DROP TABLE things");
        assert!(!db.step(false).unwrap());
    }

    #[test]
    fn a_row_that_others_refer_to_stays() {
        let db = database(&[
            "CREATE TABLE chests (id INTEGER PRIMARY KEY, name TEXT)",
            "CREATE TABLE items (id INTEGER PRIMARY KEY, chest INTEGER REFERENCES chests)",
        ]);
        db.insert_row("chests", vec![json!("gold")]).unwrap();
        db.connection
            .write()
            .execute_batch("INSERT INTO items VALUES (1, 1)")
            .unwrap();
        assert!(!db.step(false).unwrap());
        assert_eq!(db.get_row_count("chests").unwrap(), 1);
    }

    #[test]
    fn a_refused_edit_is_no_step_and_leaves_nothing_behind() {
        let db = database(&["CREATE TABLE things (id INTEGER PRIMARY KEY, name TEXT UNIQUE)"]);
        db.insert_row("things", vec![json!("a")]).unwrap();
        assert!(db.insert_row("things", vec![json!("a")]).is_err());
        assert_eq!(lock(&db.history).len(), 1);
        db.insert_row("things", vec![json!("b")]).unwrap();
        let left: i64 = db
            .connection
            .read()
            .query_row("SELECT count(*) FROM sqlite_temp_master", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn only_statements_that_change_rows_count() {
        for sql in [
            "delete from a",
            " -- why\n/* x */ Update a set b=1",
            "WITH x AS (SELECT 1) DELETE FROM a",
        ] {
            assert!(changes_rows(sql), "{sql}");
        }
        for sql in ["", "-- delete", "DROP TABLE a", "VACUUM", "BEGIN"] {
            assert!(!changes_rows(sql), "{sql}");
        }
    }
}
