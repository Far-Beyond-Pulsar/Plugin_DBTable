# Table Editor

Open SQLite databases inside Pulsar, look through their tables and edit the rows.

<img width="1920" height="1080" alt="image" src="https://github.com/user-attachments/assets/44041b91-1fbc-4c84-91c6-cf38354adfd8" />
<img width="1920" height="1080" alt="image" src="https://github.com/user-attachments/assets/8f4c2fea-a262-4599-8de1-bb99442ed281" />

## Getting started

In **Files**, double-click a `.db`, `.sqlite` or `.sqlite3` file.

## What you need

Pulsar. The plugin comes with the engine and is on by default, so there is nothing to install. A project can turn it off in its `Pulsar.toml`:

```toml
[plugins]
"pulsar.table_editor" = false
```

- No separate SQLite install: the plugin builds SQLite in.
