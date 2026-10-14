// Migrations are constructed by domain, and stored in a table in the connection db with domain name,
// effected tables, actual query text, and order.
// If a migration is run and any of the query texts don't match, the app panics on startup (maybe fallback
// to creating a new db?)
// Otherwise any missing migrations are run on the connection

use std::ffi::CString;

use anyhow::{Context as _, Result};
use indoc::{formatdoc, indoc};
use libsqlite3_sys::sqlite3_exec;
use thiserror::Error;

use crate::connection::Connection;

/// The database has completed migrations that the caller doesn't know about, because a newer
/// version of the app migrated it, and they aren't all additive. Its schema may no longer match
/// what this version expects.
#[derive(Debug, Error)]
#[error(
    "{domain} has {completed} completed migrations, but only {known} are known. A newer version likely migrated this database."
)]
pub struct UnknownMigrationsError {
    domain: &'static str,
    known: usize,
    completed: usize,
}

/// Whether a migration only creates tables or indexes, or adds columns. A version of the app
/// that doesn't know such a migration still works, because its queries name their columns.
/// A unique index isn't additive: rows that the older version inserts can violate it.
fn is_additive_migration(migration: &str) -> bool {
    migration.split(';').all(|statement| {
        let mut words = statement.split_whitespace().map(str::to_ascii_uppercase);
        match words.next().as_deref() {
            None => true,
            Some("CREATE") => matches!(words.next().as_deref(), Some("TABLE" | "INDEX")),
            Some("ALTER") => {
                words.next().as_deref() == Some("TABLE") && words.nth(1).as_deref() == Some("ADD")
            }
            _ => false,
        }
    })
}

impl Connection {
    fn eager_exec(&self, sql: &str) -> anyhow::Result<()> {
        let sql_str = CString::new(sql).context("Error creating cstr")?;
        unsafe {
            sqlite3_exec(
                self.sqlite3,
                sql_str.as_c_str().as_ptr(),
                None,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
        self.last_error()
            .with_context(|| format!("Prepare call failed for query:\n{}", sql))?;

        Ok(())
    }

    /// Migrate the database, for the given domain.
    /// Note: Unlike everything else in SQLez, migrations are run eagerly, without first
    /// preparing the SQL statements. This makes it possible to do multi-statement schema
    /// updates in a single string without running into prepare errors.
    pub fn migrate(
        &self,
        domain: &'static str,
        migrations: &[&'static str],
        should_allow_migration_change: &mut dyn FnMut(usize, &str, &str) -> bool,
    ) -> Result<()> {
        self.migrate_with_relocation(
            domain,
            migrations,
            should_allow_migration_change,
            &mut |_, _, _| None,
        )
    }

    /// Like [`Self::migrate`], and also accepts a journal entry that another build of the
    /// application recorded at the wrong step. `relocate_migration(index, proposed, stored)`
    /// names the step of `migrations` that the stored entry really is. The entry is moved there
    /// only when its SQL is identical and its column already exists, so every step in between
    /// then runs normally and the moved step is not run twice.
    pub fn migrate_with_relocation(
        &self,
        domain: &'static str,
        migrations: &[&'static str],
        should_allow_migration_change: &mut dyn FnMut(usize, &str, &str) -> bool,
        relocate_migration: &mut dyn FnMut(usize, &str, &str) -> Option<usize>,
    ) -> Result<()> {
        self.with_savepoint("migrating", || {
            // Setup the migrations table unconditionally
            self.exec(indoc! {"
                CREATE TABLE IF NOT EXISTS migrations (
                    domain TEXT,
                    step INTEGER,
                    migration TEXT
                )"})?()?;

            let mut completed_migrations: std::collections::BTreeMap<usize, String> = self
                .select_bound::<&str, (String, usize, String)>(indoc! {"
                    SELECT domain, step, migration FROM migrations
                    WHERE domain = ?
                    ORDER BY step
                    "})?(domain)?
            .into_iter()
            .map(|(_, step, migration)| (step, migration))
            .collect();

            let mut relocated = false;
            for (index, proposed) in migrations.iter().enumerate() {
                let Some(stored) = completed_migrations.get(&index) else {
                    continue;
                };
                if stored.as_str() == *proposed {
                    continue;
                }
                let proposed =
                    sqlformat::format(proposed, &sqlformat::QueryParams::None, Default::default());
                let stored = sqlformat::format(
                    stored,
                    &sqlformat::QueryParams::None,
                    Default::default(),
                );
                if stored == proposed {
                    continue;
                }
                let Some(to) = relocate_migration(index, &proposed, &stored) else {
                    continue;
                };
                let confirmed = to > index
                    && to < migrations.len()
                    && !completed_migrations.contains_key(&to)
                    && stored
                        == sqlformat::format(
                            migrations[to],
                            &sqlformat::QueryParams::None,
                            Default::default(),
                        )
                    && match added_column(&stored) {
                        Some((table, column)) => {
                            self.select_row_bound::<(&str, &str), i64>(
                                "SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = ?",
                            )?((table.as_str(), column.as_str()))?
                                == Some(1)
                        }
                        None => false,
                    };
                if !confirmed {
                    continue;
                }
                self.exec_bound::<(&str, usize, usize)>(
                    "UPDATE migrations SET step = ?3 WHERE domain = ?1 AND step = ?2",
                )?((domain, index, to))?;
                if let Some(stored) = completed_migrations.remove(&index) {
                    completed_migrations.insert(to, stored);
                }
                relocated = true;
            }

            if completed_migrations
                .iter()
                .any(|(&step, migration)| step >= migrations.len() && !is_additive_migration(migration))
            {
                anyhow::bail!(UnknownMigrationsError {
                    domain,
                    known: migrations.len(),
                    completed: completed_migrations.len(),
                });
            }

            let mut store_completed_migration = self
                .exec_bound("INSERT INTO migrations (domain, step, migration) VALUES (?, ?, ?)")?;

            let mut did_migrate = relocated;
            for (index, migration) in migrations.iter().enumerate() {
                if completed_migrations
                    .get(&index)
                    .is_some_and(|completed| completed.as_str() == *migration)
                {
                    continue;
                }
                let migration =
                    sqlformat::format(migration, &sqlformat::QueryParams::None, Default::default());
                if let Some(completed_migration) = completed_migrations.get(&index) {
                    // Reformat completed migrations with the current `sqlformat` version, so that past migrations stored
                    // conform to the new formatting rules.
                    let completed_migration = sqlformat::format(
                        completed_migration,
                        &sqlformat::QueryParams::None,
                        Default::default(),
                    );
                    if completed_migration == migration {
                        // Migration already run. Continue
                        continue;
                    } else if should_allow_migration_change(index, &completed_migration, &migration)
                    {
                        continue;
                    } else {
                        anyhow::bail!(formatdoc! {"
                            Migration changed for {domain} at step {index}

                            Stored migration:
                            {completed_migration}

                            Proposed migration:
                            {migration}"});
                    }
                }

                self.eager_exec(&migration)?;
                did_migrate = true;
                store_completed_migration((domain, index, migration))?;
            }

            if did_migrate {
                self.delete_rows_with_orphaned_foreign_key_references()?;
                self.exec("PRAGMA foreign_key_check;")?()?;
            }

            Ok(())
        })
    }

    /// Delete any rows that were orphaned by a migration. This is needed
    /// because we disable foreign key constraints during migrations, so
    /// that it's possible to re-create a table with the same name, without
    /// deleting all associated data.
    fn delete_rows_with_orphaned_foreign_key_references(&self) -> Result<()> {
        let foreign_key_info: Vec<(String, String, String, String)> = self.select(
            r#"
                SELECT DISTINCT
                    schema.name as child_table,
                    foreign_keys.[from] as child_key,
                    foreign_keys.[table] as parent_table,
                    foreign_keys.[to] as parent_key
                FROM sqlite_schema schema
                JOIN pragma_foreign_key_list(schema.name) foreign_keys
                WHERE
                    schema.type = 'table' AND
                    schema.name NOT LIKE "sqlite_%"
            "#,
        )?()?;

        if !foreign_key_info.is_empty() {
            log::info!(
                "Found {} foreign key relationships to check",
                foreign_key_info.len()
            );
        }

        for (child_table, child_key, parent_table, parent_key) in foreign_key_info {
            self.exec(&format!(
                "
                DELETE FROM {child_table}
                WHERE {child_key} IS NOT NULL and {child_key} NOT IN
                (SELECT {parent_key} FROM {parent_table})
                "
            ))?()?;
        }

        Ok(())
    }
}

/// The table and column of a `ALTER TABLE <table> ADD COLUMN <column> ...` statement.
fn added_column(migration: &str) -> Option<(String, String)> {
    let mut words = migration.split_whitespace();
    let (alter, table_keyword, table, add, column_keyword, column) = (
        words.next()?,
        words.next()?,
        words.next()?,
        words.next()?,
        words.next()?,
        words.next()?,
    );
    (alter.eq_ignore_ascii_case("ALTER")
        && table_keyword.eq_ignore_ascii_case("TABLE")
        && add.eq_ignore_ascii_case("ADD")
        && column_keyword.eq_ignore_ascii_case("COLUMN"))
    .then(|| (table.to_string(), column.trim_end_matches(';').to_string()))
}

#[cfg(test)]
mod test {
    use indoc::indoc;

    use crate::{
        connection::Connection,
        migrations::{UnknownMigrationsError, is_additive_migration},
    };

    #[test]
    fn test_migrations_are_added_to_table() {
        let connection = Connection::open_memory(Some("migrations_are_added_to_table"));

        // Create first migration with a single step and run it
        connection
            .migrate(
                "test",
                &[indoc! {"
                CREATE TABLE test1 (
                    a TEXT,
                    b TEXT
                )"}],
                &mut disallow_migration_change,
            )
            .unwrap();

        // Verify it got added to the migrations table
        assert_eq!(
            &connection
                .select::<String>("SELECT (migration) FROM migrations")
                .unwrap()()
            .unwrap()[..],
            &[indoc! {"CREATE TABLE test1 (a TEXT, b TEXT)"}],
        );

        // Add another step to the migration and run it again
        connection
            .migrate(
                "test",
                &[
                    indoc! {"
                    CREATE TABLE test1 (
                        a TEXT,
                        b TEXT
                    )"},
                    indoc! {"
                    CREATE TABLE test2 (
                        c TEXT,
                        d TEXT
                    )"},
                ],
                &mut disallow_migration_change,
            )
            .unwrap();

        // Verify it is also added to the migrations table
        assert_eq!(
            &connection
                .select::<String>("SELECT (migration) FROM migrations")
                .unwrap()()
            .unwrap()[..],
            &[
                indoc! {"CREATE TABLE test1 (a TEXT, b TEXT)"},
                indoc! {"CREATE TABLE test2 (c TEXT, d TEXT)"},
            ],
        );
    }

    #[test]
    fn test_migration_setup_works() {
        let connection = Connection::open_memory(Some("migration_setup_works"));

        connection
            .exec(indoc! {"
                CREATE TABLE IF NOT EXISTS migrations (
                    domain TEXT,
                    step INTEGER,
                    migration TEXT
                );"})
            .unwrap()()
        .unwrap();

        let mut store_completed_migration = connection
            .exec_bound::<(&str, usize, String)>(indoc! {"
                INSERT INTO migrations (domain, step, migration)
                VALUES (?, ?, ?)"})
            .unwrap();

        let domain = "test_domain";
        for i in 0..5 {
            // Create a table forcing a schema change
            connection
                .exec(&format!("CREATE TABLE table{} ( test TEXT );", i))
                .unwrap()()
            .unwrap();

            store_completed_migration((domain, i, i.to_string())).unwrap();
        }
    }

    #[test]
    fn migrations_dont_rerun() {
        let connection = Connection::open_memory(Some("migrations_dont_rerun"));

        // Create migration which clears a table

        // Manually create the table for that migration with a row
        connection
            .exec(indoc! {"
                CREATE TABLE test_table (
                    test_column INTEGER
                );"})
            .unwrap()()
        .unwrap();
        connection
            .exec(indoc! {"
            INSERT INTO test_table (test_column) VALUES (1);"})
            .unwrap()()
        .unwrap();

        assert_eq!(
            connection
                .select_row::<usize>("SELECT * FROM test_table")
                .unwrap()()
            .unwrap(),
            Some(1)
        );

        // Run the migration verifying that the row got dropped
        connection
            .migrate(
                "test",
                &["DELETE FROM test_table"],
                &mut disallow_migration_change,
            )
            .unwrap();
        assert_eq!(
            connection
                .select_row::<usize>("SELECT * FROM test_table")
                .unwrap()()
            .unwrap(),
            None
        );

        // Recreate the dropped row
        connection
            .exec("INSERT INTO test_table (test_column) VALUES (2)")
            .unwrap()()
        .unwrap();

        // Run the same migration again and verify that the table was left unchanged
        connection
            .migrate(
                "test",
                &["DELETE FROM test_table"],
                &mut disallow_migration_change,
            )
            .unwrap();
        assert_eq!(
            connection
                .select_row::<usize>("SELECT * FROM test_table")
                .unwrap()()
            .unwrap(),
            Some(2)
        );
    }

    #[test]
    fn changed_migration_fails() {
        let connection = Connection::open_memory(Some("changed_migration_fails"));

        // Create a migration with two steps and run it
        connection
            .migrate(
                "test migration",
                &[
                    "CREATE TABLE test (col INTEGER)",
                    "INSERT INTO test (col) VALUES (1)",
                ],
                &mut disallow_migration_change,
            )
            .unwrap();

        let mut migration_changed = false;

        // Create another migration with the same domain but different steps
        let second_migration_result = connection.migrate(
            "test migration",
            &[
                "CREATE TABLE test (color INTEGER )",
                "INSERT INTO test (color) VALUES (1)",
            ],
            &mut |_, old, new| {
                assert_eq!(old, "CREATE TABLE test (col INTEGER)");
                assert_eq!(new, "CREATE TABLE test (color INTEGER)");
                migration_changed = true;
                false
            },
        );

        // Verify new migration returns error when run
        assert!(second_migration_result.is_err())
    }

    #[test]
    fn migrations_from_newer_version() {
        let connection = Connection::open_memory(Some("migrations_from_newer_version"));
        let migrations = [
            "CREATE TABLE test (col INTEGER)",
            "ALTER TABLE test ADD COLUMN added TEXT; CREATE INDEX test_col ON test (col)",
            "ALTER TABLE test RENAME COLUMN col TO renamed",
        ];
        let migrate = |known| {
            connection.migrate("test", &migrations[..known], &mut disallow_migration_change)
        };

        migrate(2).unwrap();
        migrate(1).unwrap();

        migrate(3).unwrap();
        assert!(migrate(2).unwrap_err().is::<UnknownMigrationsError>());
        assert!(migrate(1).unwrap_err().is::<UnknownMigrationsError>());
    }

    #[test]
    fn non_additive_migrations() {
        for migration in [
            "CREATE UNIQUE INDEX test_col ON test (col)",
            "ALTER TABLE test DROP COLUMN col",
            "CREATE TABLE test_2 (col INTEGER); DROP TABLE test",
            "UPDATE test SET col = 1",
        ] {
            assert!(!is_additive_migration(migration), "{migration}");
        }
    }

    #[test]
    fn test_create_alter_drop() {
        let connection = Connection::open_memory(Some("test_create_alter_drop"));

        connection
            .migrate(
                "first_migration",
                &["CREATE TABLE table1(a TEXT) STRICT;"],
                &mut disallow_migration_change,
            )
            .unwrap();

        connection
            .exec("INSERT INTO table1(a) VALUES (\"test text\");")
            .unwrap()()
        .unwrap();

        connection
            .migrate(
                "second_migration",
                &[indoc! {"
                    CREATE TABLE table2(b TEXT) STRICT;

                    INSERT INTO table2 (b)
                    SELECT a FROM table1;

                    DROP TABLE table1;

                    ALTER TABLE table2 RENAME TO table1;
                "}],
                &mut disallow_migration_change,
            )
            .unwrap();

        let res = &connection.select::<String>("SELECT b FROM table1").unwrap()().unwrap()[0];

        assert_eq!(res, "test text");
    }

    fn disallow_migration_change(_: usize, _: &str, _: &str) -> bool {
        false
    }

    fn journal_steps(connection: &Connection, domain: &str) -> Option<i64> {
        connection
            .select_row_bound::<&str, i64>("SELECT COUNT(*) FROM migrations WHERE domain = ?")
            .unwrap()(domain)
        .unwrap()
    }

    #[test]
    fn test_relocated_migration_runs_skipped_steps_once() {
        let connection =
            Connection::open_memory(Some("test_relocated_migration_runs_skipped_steps_once"));
        let create = "CREATE TABLE items(id INTEGER) STRICT;";
        let relocated = "ALTER TABLE items ADD COLUMN extra TEXT;";
        connection
            .migrate("relocation", &[create, relocated], &mut disallow_migration_change)
            .unwrap();
        connection
            .exec("INSERT INTO items(id, extra) VALUES (1, 'kept')")
            .unwrap()()
        .unwrap();

        let wanted = [create, "CREATE TABLE audit(id INTEGER) STRICT;", relocated];
        for _ in 0..2 {
            connection
                .migrate_with_relocation(
                    "relocation",
                    &wanted,
                    &mut disallow_migration_change,
                    &mut |index, _, _| (index == 1).then_some(2),
                )
                .unwrap();
        }

        assert_eq!(journal_steps(&connection, "relocation"), Some(3));
        assert_eq!(
            connection
                .select_row::<String>("SELECT extra FROM items")
                .unwrap()()
            .unwrap(),
            Some("kept".to_string())
        );
        assert_eq!(
            connection
                .select_row::<i64>("SELECT COUNT(*) FROM sqlite_schema WHERE name = 'audit'")
                .unwrap()()
            .unwrap(),
            Some(1)
        );
    }

    #[test]
    fn test_relocation_requires_identical_sql_and_an_existing_column() {
        let connection = Connection::open_memory(Some(
            "test_relocation_requires_identical_sql_and_an_existing_column",
        ));
        let create = "CREATE TABLE items(id INTEGER) STRICT;";
        connection
            .migrate(
                "relocation",
                &[create, "ALTER TABLE items ADD COLUMN other TEXT;"],
                &mut disallow_migration_change,
            )
            .unwrap();

        let wanted = [
            create,
            "CREATE TABLE audit(id INTEGER) STRICT;",
            "ALTER TABLE items ADD COLUMN extra TEXT;",
        ];
        // The stored step is not the SQL of the step it claims to be.
        assert!(
            connection
                .migrate_with_relocation(
                    "relocation",
                    &wanted,
                    &mut disallow_migration_change,
                    &mut |index, _, _| (index == 1).then_some(2),
                )
                .is_err()
        );
        // Without an opt-in from the domain, a changed step is still rejected.
        assert!(
            connection
                .migrate("relocation", &wanted, &mut disallow_migration_change)
                .is_err()
        );
        assert_eq!(journal_steps(&connection, "relocation"), Some(2));

        let missing_column = Connection::open_memory(Some(
            "test_relocation_rejects_missing_physical_column",
        ));
        missing_column
            .migrate(
                "relocation",
                &[create, "ALTER TABLE items ADD COLUMN extra TEXT;"],
                &mut disallow_migration_change,
            )
            .unwrap();
        missing_column
            .exec("ALTER TABLE items DROP COLUMN extra;")
            .unwrap()()
            .unwrap();
        let stored_migration = |connection: &Connection| {
            connection
                .select_row::<String>(
                    "SELECT migration FROM migrations WHERE domain = 'relocation' AND step = 1",
                )
                .unwrap()()
                .unwrap()
        };
        let before = stored_migration(&missing_column).expect("step 1 was recorded");
        assert!(
            missing_column
                .migrate_with_relocation(
                    "relocation",
                    &wanted,
                    &mut disallow_migration_change,
                    &mut |index, _, _| (index == 1).then_some(2),
                )
                .is_err()
        );
        assert_eq!(journal_steps(&missing_column, "relocation"), Some(2));
        assert_eq!(stored_migration(&missing_column), Some(before));

        let no_opt_in = Connection::open_memory(Some("test_relocation_requires_opt_in"));
        no_opt_in
            .migrate(
                "relocation",
                &[create, "ALTER TABLE items ADD COLUMN extra TEXT;"],
                &mut disallow_migration_change,
            )
            .unwrap();
        assert!(
            no_opt_in
                .migrate("relocation", &wanted, &mut disallow_migration_change)
                .is_err()
        );
    }
}
