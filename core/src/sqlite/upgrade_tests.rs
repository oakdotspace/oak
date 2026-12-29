//! Opening a repository an older version wrote, when something goes wrong or
//! happens at the same time. `cli/tests/it/older_stores.rs` checks that the
//! content comes through.

use std::collections::BTreeMap;
use std::sync::Barrier;

use super::*;

/// The baseline as first squashed: `message` required, and foreign keys on
/// branch names. 0001 relaxes both.
fn strict_baseline() -> String {
    let relaxed = [
        ("    message TEXT,\n", "    message TEXT NOT NULL,\n"),
        (
            "    FOREIGN KEY (parent_hash) REFERENCES commits(hash)\n",
            "    FOREIGN KEY (branch_name) REFERENCES branches(name),\n    \
             FOREIGN KEY (parent_hash) REFERENCES commits(hash)\n",
        ),
        (
            "    FOREIGN KEY (head_hash) REFERENCES commits(hash)\n",
            "    FOREIGN KEY (branch_name) REFERENCES branches(name),\n    \
             FOREIGN KEY (head_hash) REFERENCES commits(hash)\n",
        ),
    ];
    relaxed
        .iter()
        .fold(MIGRATION_BASELINE.to_string(), |sql, (from, to)| {
            assert_eq!(sql.matches(from).count(), 1, "{from}");
            sql.replace(from, to)
        })
}

/// A repository whose last migration is `MIGRATIONS[level]`, with a described
/// branch, a commit and a tag.
fn store_at(path: &Path, level: usize) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = OFF;
         PRAGMA legacy_alter_table = ON;
         CREATE TABLE schema_migrations (
             version TEXT PRIMARY KEY,
             applied_at TEXT NOT NULL DEFAULT (datetime('now')),
             succeeded INTEGER NOT NULL DEFAULT 1
         );",
    )
    .unwrap();
    for (i, m) in MIGRATIONS[..=level].iter().enumerate() {
        if i == 0 {
            conn.execute_batch(&strict_baseline()).unwrap();
            conn.execute_batch(
                "INSERT INTO branches (name, description, created_at)
                     VALUES ('work', 'my words', '2026-05-06 00:00:00');
                 INSERT INTO commits (hash, branch_name, manifest_hash, author, message, timestamp)
                     VALUES ('c1', 'work', 't1', 'me', 'kept', '2026-05-06T00:00:00+00:00');
                 INSERT INTO branch_heads VALUES ('work', 'c1');
                 INSERT INTO tags VALUES ('v1', 'c1', '2026-05-06 00:00:00');",
            )
            .unwrap();
        } else {
            conn.execute_batch(m.sql).unwrap();
        }
        conn.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [m.version],
        )
        .unwrap();
    }
    conn.execute_batch("PRAGMA legacy_alter_table = OFF; PRAGMA foreign_keys = ON;")
        .unwrap();
    conn
}

/// Every table's columns and foreign keys, every index, and every row but
/// the times migrations ran.
fn dump(conn: &Connection) -> BTreeMap<String, Vec<String>> {
    let rows = |sql: &str| -> Vec<String> {
        let mut stmt = conn.prepare(sql).unwrap();
        let width = stmt.column_count();
        stmt.query_map([], |row| {
            (0..width)
                .map(|i| row.get::<_, rusqlite::types::Value>(i))
                .collect::<rusqlite::Result<Vec<_>>>()
                .map(|values| format!("{values:?}"))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
    };
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    let mut all = BTreeMap::new();
    all.insert(
        "indexes".to_string(),
        rows("SELECT name, tbl_name FROM sqlite_master WHERE type = 'index' ORDER BY name"),
    );
    for name in names {
        // Left for older versions to fail on, whatever is asked of it.
        if name == "schema_migrations" && all.contains_key("migrations") {
            continue;
        }
        let mut about = rows(&format!("PRAGMA table_info({name})"));
        about.extend(rows(&format!("PRAGMA foreign_key_list({name})")));
        about.extend(if name.ends_with("migrations") {
            rows(&format!(
                "SELECT version, succeeded FROM {name} ORDER BY version"
            ))
        } else {
            rows(&format!("SELECT * FROM {name}"))
        });
        all.insert(name, about);
    }
    all
}

fn dump_file(path: &Path) -> BTreeMap<String, Vec<String>> {
    dump(&Connection::open(path).unwrap())
}

/// What a clean upgrade of `store_at(level)` ends as.
fn upgraded(level: usize) -> BTreeMap<String, Vec<String>> {
    let temp = tempfile::TempDir::new().unwrap();
    let path = temp.path().join("oak.db");
    drop(store_at(&path, level));
    drop(SqliteRepository::open(&path).unwrap());
    let result = dump_file(&path);
    let versions: Vec<String> = MIGRATIONS
        .iter()
        .map(|m| format!("[Text({:?}), Integer(1)]", m.version))
        .collect();
    assert!(result["migrations"].ends_with(&versions));
    result
}

/// An upgrade that stops partway leaves the old schema and every row, so the
/// version that wrote the repository still opens it.
#[test]
fn an_upgrade_that_stops_partway_changes_nothing() {
    for (level, last) in MIGRATIONS.iter().enumerate() {
        let temp = tempfile::TempDir::new().unwrap();
        let conn = store_at(&temp.path().join("oak.db"), level);
        let before = dump(&conn);

        let mut migrations: Vec<Migration> = MIGRATIONS
            .iter()
            .map(|m| Migration {
                version: m.version,
                sql: m.sql,
            })
            .collect();
        migrations.push(Migration {
            version: "0021_stops",
            sql: "CREATE TABLE half_done (x); INSERT INTO no_such_table VALUES (1);",
        });
        let error = apply_migrations(&conn, &migrations).unwrap_err();
        assert!(error.to_string().contains("0021_stops"), "{error}");
        assert_eq!(dump(&conn), before, "from {}", last.version);
        let enforced: bool = conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert!(enforced);
    }
}

/// Older versions ran a migration's statements one by one. Killed between any
/// two of them, they left a repository that no version could open again, or
/// one that forgot which descriptions the server hadn't seen.
#[test]
fn a_migration_an_older_version_left_half_done_is_finished() {
    for (level, m) in MIGRATIONS.iter().enumerate().skip(1) {
        // These were one transaction each.
        if ["0001", "0002", "0009", "0018", "0020"].contains(&&m.version[..4]) {
            continue;
        }
        let sql: String = m
            .sql
            .lines()
            .filter(|line| !line.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        let statements: Vec<&str> = sql.split_inclusive(';').collect();
        let expected = upgraded(level - 1);
        for done in 1..statements.len() {
            let temp = tempfile::TempDir::new().unwrap();
            let path = temp.path().join("oak.db");
            let conn = store_at(&path, level - 1);
            conn.execute_batch(&statements[..done].concat()).unwrap();
            drop(conn);

            let at = format!("{} after {done} statements", m.version);
            SqliteRepository::open(&path).unwrap_or_else(|e| panic!("{at}: {e}"));
            assert_eq!(dump_file(&path), expected, "{at}");
        }
    }
}

/// Several commands run at once right after an upgrade of Oak. All of them
/// work, and the schema ends as if one had run.
#[test]
fn commands_that_upgrade_a_repository_at_once_all_open_it() {
    let expected = upgraded(0);
    for _ in 0..20 {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("oak.db");
        drop(store_at(&path, 0));
        let start = Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    start.wait();
                    SqliteRepository::open(&path).unwrap();
                });
            }
        });
        assert_eq!(dump_file(&path), expected);
    }
}

/// A repository a newer version upgraded is refused, saying what to do, and
/// its file isn't written.
#[test]
fn a_repository_from_a_newer_version_is_refused_untouched() {
    let temp = tempfile::TempDir::new().unwrap();
    let path = temp.path().join("oak.db");
    drop(SqliteRepository::open(&path).unwrap());
    let conn = Connection::open(&path).unwrap();
    // A journal mode and permissions `open` would otherwise change.
    conn.execute_batch(
        "PRAGMA journal_mode = DELETE;
         INSERT INTO migrations (version) VALUES ('9999_from_the_future');",
    )
    .unwrap();
    drop(conn);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o640)).unwrap();
    }
    let permissions = std::fs::metadata(&path).unwrap().permissions();
    let before = std::fs::read(&path).unwrap();

    for opened in [
        SqliteRepository::open(&path),
        SqliteRepository::open_read_only(&path),
    ] {
        let error = opened.err().expect("refused").to_string();
        assert!(error.contains("newer version of Oak"), "{error}");
        assert!(error.contains("oak upgrade"), "{error}");
    }
    assert!(std::fs::read(&path).unwrap() == before);
    assert_eq!(std::fs::metadata(&path).unwrap().permissions(), permissions);
}

/// Versions from before the baseline was squashed recorded other names. Those
/// are old, not new: the repository opens, read-only too.
#[test]
fn a_repository_from_before_the_squashed_baseline_opens() {
    let temp = tempfile::TempDir::new().unwrap();
    let path = temp.path().join("oak.db");
    let conn = store_at(&path, 0);
    conn.execute_batch(
        "DELETE FROM schema_migrations;
         INSERT INTO schema_migrations (version) VALUES ('001_initial');",
    )
    .unwrap();
    drop(conn);

    let error = SqliteRepository::open_read_only(&path).err().unwrap();
    assert!(error.to_string().contains("older version"), "{error}");
    let repo = SqliteRepository::open(&path).unwrap();
    assert!(repo.get_branch("work").unwrap().is_some());
    drop(repo);
    SqliteRepository::open_read_only(&path).unwrap();
}

/// Versions before 0.140 don't check for a newer schema, and would take a
/// file stored as chunks for a damaged one. What they read first fails, with
/// words that say what to do, and nothing is written.
#[test]
fn versions_that_dont_know_chunked_files_stop_at_the_door() {
    for level in [None, Some(0), Some(19)] {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("oak.db");
        if let Some(level) = level {
            drop(store_at(&path, level));
        }
        drop(SqliteRepository::open(&path).unwrap());

        let conn = Connection::open(&path).unwrap();
        let before = dump(&conn);
        for (sql, why) in [
            // What they ask on every open.
            (
                "SELECT version FROM schema_migrations WHERE succeeded = 1",
                "run oak upgrade",
            ),
            (
                "SELECT 1 FROM schema_migrations WHERE version = '0019_x' AND succeeded = 1",
                "run oak upgrade",
            ),
        ] {
            let error = conn
                .query_row(sql, [], |row| row.get::<_, rusqlite::types::Value>(0))
                .unwrap_err();
            assert!(error.to_string().contains(why), "{level:?}: {error}");
        }
        conn.execute(
            "INSERT INTO schema_migrations (version) VALUES ('0020_x')",
            [],
        )
        .unwrap_err();
        assert_eq!(dump(&conn), before);
        // And doesn't stop this one, or a compaction.
        conn.execute_batch("VACUUM").unwrap();
        drop(conn);
        SqliteRepository::open(&path).unwrap();
        SqliteRepository::open_read_only(&path).unwrap();
    }
}
