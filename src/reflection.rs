use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SqlType {
    Integer,
    Real,
    Text,
    Blob,
    Boolean,
    DateTime,
    ForeignKey { table: String },
}

impl SqlType {
    pub fn to_sql_string(&self) -> String {
        match self {
            SqlType::Integer => "INTEGER".to_string(),
            SqlType::Real => "REAL".to_string(),
            SqlType::Text => "TEXT".to_string(),
            SqlType::Blob => "BLOB".to_string(),
            SqlType::Boolean => "INTEGER".to_string(), // SQLite doesn't have native boolean
            SqlType::DateTime => "TEXT".to_string(),   // Store as ISO 8601 string
            SqlType::ForeignKey { table } => format!("INTEGER REFERENCES {}(id)", table),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldSchema {
    pub name: String,
    pub sql_type: SqlType,
    pub nullable: bool,
    pub is_foreign_key: bool,
    pub foreign_table: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeSchema {
    pub type_name: String,
    pub table_name: String,
    pub fields: Vec<FieldSchema>,
    pub has_sub_structs: bool,
}

impl TypeSchema {
    pub fn new(type_name: impl Into<String>) -> Self {
        let type_name = type_name.into();
        let table_name = to_snake_case(&type_name);

        Self {
            type_name,
            table_name,
            fields: vec![],
            has_sub_structs: false,
        }
    }

    pub fn add_field(&mut self, name: impl Into<String>, sql_type: SqlType, nullable: bool) {
        let name = name.into();
        let (is_foreign_key, foreign_table) = match &sql_type {
            SqlType::ForeignKey { table } => (true, Some(table.clone())),
            _ => (false, None),
        };

        self.fields.push(FieldSchema {
            name,
            sql_type,
            nullable,
            is_foreign_key,
            foreign_table,
        });

        if is_foreign_key {
            self.has_sub_structs = true;
        }
    }

    pub fn to_create_table_sql(&self) -> String {
        let mut columns = vec!["    id INTEGER PRIMARY KEY AUTOINCREMENT".to_string()];
        columns.extend(self.fields.iter().map(|field| {
            let null_constraint = if field.nullable { "" } else { " NOT NULL" };
            format!(
                "    {} {}{}",
                field.name,
                field.sql_type.to_sql_string(),
                null_constraint
            )
        }));

        // SQL takes no comma after the last column.
        format!(
            "CREATE TABLE IF NOT EXISTS {} (\n{}\n);",
            self.table_name,
            columns.join(",\n")
        )
    }
}

pub fn to_snake_case(s: &str) -> String {
    let mut result = String::new();
    let mut prev_is_upper = false;

    for (i, c) in s.chars().enumerate() {
        if c.is_uppercase() {
            if i > 0 && !prev_is_upper {
                result.push('_');
            }
            result.push(c.to_lowercase().next().unwrap());
            prev_is_upper = true;
        } else {
            result.push(c);
            prev_is_upper = false;
        }
    }

    result
}

pub fn rust_type_to_sql_type(rust_type: &str) -> SqlType {
    match rust_type {
        "i8" | "i16" | "i32" | "i64" | "isize" | "u8" | "u16" | "u32" | "u64" | "usize" => {
            SqlType::Integer
        }
        "f32" | "f64" => SqlType::Real,
        "String" | "str" | "&str" => SqlType::Text,
        "bool" => SqlType::Boolean,
        "Vec<u8>" | "[u8]" | "&[u8]" => SqlType::Blob,
        "DateTime" | "chrono::DateTime" => SqlType::DateTime,
        _ => {
            if rust_type.starts_with("Option<") {
                let inner = &rust_type[7..rust_type.len() - 1];
                return rust_type_to_sql_type(inner);
            }
            SqlType::Text
        }
    }
}

pub trait TableType {
    fn schema() -> TypeSchema;
}

#[macro_export]
macro_rules! table_type {
    ($type_name:ident { $($field:ident: $field_type:ty),* $(,)? }) => {
        impl $crate::reflection::TableType for $type_name {
            fn schema() -> $crate::reflection::TypeSchema {
                let mut schema = $crate::reflection::TypeSchema::new(stringify!($type_name));

                $(
                    let rust_type = stringify!($field_type);
                    let is_nullable = rust_type.starts_with("Option<");
                    let sql_type = $crate::reflection::rust_type_to_sql_type(rust_type);
                    schema.add_field(stringify!($field), sql_type, is_nullable);
                )*

                schema
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::DatabaseManager;
    use serde_json::Value;

    #[test]
    fn a_table_is_created_for_a_type_without_foreign_keys() {
        let db = DatabaseManager::in_memory().unwrap();
        db.register_type(TypeSchema::new("Empty")).unwrap();

        let mut schema = TypeSchema::new("Item");
        schema.add_field("name", SqlType::Text, false);
        schema.add_field("weight", SqlType::Real, true);
        assert!(!schema.has_sub_structs);
        db.register_type(schema).unwrap();

        assert_eq!(db.list_tables().unwrap(), ["empty", "item"]);
        db.insert_row("item", vec![Value::from("rope"), Value::Null])
            .unwrap();
        let rows = db.fetch_rows("item", 0, 10).unwrap();
        assert_eq!(rows[0].cells[0].value, Value::from("rope"));
    }

    #[test]
    fn a_table_is_created_for_a_type_with_sub_structs() {
        let db = DatabaseManager::in_memory().unwrap();
        let mut owner = TypeSchema::new("Owner");
        owner.add_field("name", SqlType::Text, false);
        db.register_type(owner).unwrap();

        let mut pet = TypeSchema::new("Pet");
        for name in ["owner", "sitter"] {
            pet.add_field(
                name,
                SqlType::ForeignKey {
                    table: "owner".into(),
                },
                name == "sitter",
            );
        }
        pet.add_field("age", SqlType::Integer, false);
        assert!(pet.has_sub_structs);
        db.register_type(pet).unwrap();

        let keys = db.execute_query("PRAGMA foreign_key_list(pet)").unwrap();
        assert_eq!(keys.len(), 2);
        assert!(keys.iter().all(|key| key[2].value == Value::from("owner")));

        let owner = db.insert_row("owner", vec![Value::from("Sam")]).unwrap();
        db.insert_row("pet", vec![owner.into(), Value::Null, 3.into()])
            .unwrap();
        assert_eq!(db.get_row_count("pet").unwrap(), 1);
    }
}
