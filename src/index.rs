//! Measured sizes only. The caller must keep the database in a trusted local directory,
//! outside the media tree; Windows file privacy follows that directory's inherited ACL.

use rusqlite::{params, Connection, OpenFlags};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

const APPLICATION_ID: i64 = 0x5452_4653; // TRFS, not a generic SQLite database.
const VERSION: i64 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_millis(250);
const SCHEMA: &str = "CREATE TABLE track_sizes(key TEXT PRIMARY KEY, generation TEXT NOT NULL, size INTEGER NOT NULL) WITHOUT ROWID";

fn sql<T>(result: rusqlite::Result<T>, operation: &str) -> Result<T, String> {
    result.map_err(|error| format!("{operation}: {error}"))
}

fn private_path(path: &Path, create: bool) -> Result<(PathBuf, bool), String> {
    if create {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(path) {
            Ok(file) => drop(file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("create private database: {error}")),
        }
    }
    let metadata =
        fs::symlink_metadata(path).map_err(|error| format!("inspect database: {error}"))?;
    if !metadata.file_type().is_file() {
        return Err("database must be a regular file, not a symlink or directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 {
            return Err(
                "database must be private (mode 0600 or stricter) with no hard links".into(),
            );
        }
    }
    // An absolute filename also prevents SQLite's special :memory: filename semantics.
    let absolute = fs::canonicalize(path).map_err(|error| format!("resolve database: {error}"))?;
    Ok((absolute, metadata.len() == 0))
}

fn open(path: &Path) -> Result<Connection, String> {
    let connection = sql(
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        ),
        "open database",
    )?;
    // Apply the timeout before any schema access; never wait indefinitely on another writer.
    let setup = (|| {
        sql(connection.busy_timeout(BUSY_TIMEOUT), "set busy timeout")?;
        sql(
            connection.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;"),
            "configure database connection",
        )
    })();
    match setup {
        Ok(()) => Ok(connection),
        Err(error) => finish(connection, Err(error)),
    }
}

fn finish<T>(connection: Connection, result: Result<T, String>) -> Result<T, String> {
    let closed = connection.close().map_err(|(_, error)| error.to_string());
    match (result, closed) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(format!("close database: {error}")),
        (Err(error), Err(close_error)) => Err(format!("{error}; close database: {close_error}")),
    }
}

fn transaction<T>(
    connection: &Connection,
    action: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    sql(
        connection.execute_batch("BEGIN IMMEDIATE"),
        "begin index transaction",
    )?;
    let result = action().and_then(|value| {
        sql(
            connection.execute_batch("COMMIT"),
            "commit index transaction",
        )?;
        Ok(value)
    });
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            if !connection.is_autocommit() {
                sql(
                    connection.execute_batch("ROLLBACK"),
                    "roll back index transaction",
                )
                .map_err(|rollback| format!("{error}; {rollback}"))?;
            }
            Err(error)
        }
    }
}

fn identity(connection: &Connection) -> Result<(i64, i64), String> {
    let application = sql(
        connection.query_row("PRAGMA application_id", [], |row| row.get(0)),
        "read application id",
    )?;
    let version = sql(
        connection.query_row("PRAGMA user_version", [], |row| row.get(0)),
        "read schema version",
    )?;
    Ok((application, version))
}

fn validate(connection: &Connection) -> Result<(), String> {
    if identity(connection)? != (APPLICATION_ID, VERSION) {
        return Err("not a trackfs size index or unsupported schema version".into());
    }
    // Only our exact schema is supported: no extra tables, views, indexes or triggers.
    let mut statement = sql(
        connection.prepare("SELECT type, name, sql FROM sqlite_schema ORDER BY name"),
        "inspect index schema",
    )?;
    let objects = sql(
        statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        }),
        "read index schema",
    )?
    .collect::<rusqlite::Result<Vec<_>>>();
    let objects = sql(objects, "read index schema objects")?;
    if objects != [("table".into(), "track_sizes".into(), SCHEMA.into())] {
        return Err("unsupported trackfs size index schema".into());
    }
    Ok(())
}

fn require_wal(connection: &Connection) -> Result<(), String> {
    let mode: String = sql(
        connection.query_row("PRAGMA journal_mode", [], |row| row.get(0)),
        "read journal mode",
    )?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err("size index must use WAL mode; run index-init".into());
    }
    Ok(())
}

fn initialize_schema(connection: &Connection, empty: bool) -> Result<(), String> {
    if empty {
        transaction(connection, || {
            let count: i64 = sql(
                connection.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0)),
                "inspect empty database",
            )?;
            if identity(connection)? != (0, 0) || count != 0 {
                return validate(connection);
            }
            sql(connection.execute_batch(SCHEMA), "create size table")?;
            sql(
                connection.pragma_update(None, "application_id", APPLICATION_ID),
                "set application id",
            )?;
            sql(
                connection.pragma_update(None, "user_version", VERSION),
                "set schema version",
            )
        })
    } else {
        // Reject unrelated/version-mismatched files before changing their journal mode.
        validate(connection)
    }
}

pub fn init(path: &Path) -> Result<(), String> {
    let result = (|| {
        let (absolute, empty) = private_path(path, true)?;
        let connection = open(&absolute)?;
        let result = (|| {
            initialize_schema(&connection, empty)?;
            let mode: String = sql(
                connection.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0)),
                "enable WAL",
            )?;
            if !mode.eq_ignore_ascii_case("wal") {
                return Err(format!("cannot enable WAL (SQLite returned {mode})"));
            }
            validate(&connection)
        })();
        finish(connection, result)
    })();
    result.map_err(|error| format!("index {}: {error}", path.display()))
}

fn digest(value: &str, name: &str) -> Result<(), String> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(format!(
            "{name} must be 64 lowercase SHA-256 hex characters"
        ));
    }
    Ok(())
}

pub fn put(path: &Path, key: &str, generation: &str, size: u64) -> Result<(), String> {
    // Validate every value before opening a database or touching its sidecars.
    digest(key, "KEY")?;
    digest(generation, "GENERATION")?;
    let size = i64::try_from(size).map_err(|_| "SIZE exceeds the positive SQLite i64 range")?;
    if size <= 0 {
        return Err("SIZE must be positive".into());
    }
    let result = (|| {
        let (absolute, _) = private_path(path, false)?;
        let connection = open(&absolute)?;
        let result = (|| {
            validate(&connection)?;
            require_wal(&connection)?;
            transaction(&connection, || {
                // Recheck under the write lock so schema changes cannot race the upsert.
                validate(&connection)?;
                let changed = sql(
                    connection.execute(
                        "INSERT INTO track_sizes(key, generation, size) VALUES (?1, ?2, ?3) ON CONFLICT(key) DO UPDATE SET generation=excluded.generation, size=excluded.size",
                        params![key, generation, size],
                    ),
                    "upsert measured size",
                )?;
                if changed != 1 {
                    return Err(format!("upsert affected {changed} rows, expected one"));
                }
                Ok(())
            })
        })();
        finish(connection, result)
    })();
    result.map_err(|error| format!("index {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    const KEY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const GENERATION: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const NEXT: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static SEQUENCE: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "trackfs-index-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn path(&self) -> PathBuf {
            self.0.join("sizes 非ASCII.sqlite")
        }

        fn connect(&self) -> Connection {
            Connection::open(self.path()).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).expect("remove test index directory");
        }
    }

    fn measured(fixture: &Fixture, generation: &str) -> Option<i64> {
        use rusqlite::OptionalExtension;
        fixture
            .connect()
            .query_row(
                "SELECT size FROM track_sizes WHERE key=?1 AND generation=?2",
                params![KEY, generation],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
    }

    #[test]
    fn init_restart_and_generation_replacement() {
        let fixture = Fixture::new();
        init(&fixture.path()).unwrap();
        put(&fixture.path(), KEY, GENERATION, 123).unwrap();
        init(&fixture.path()).unwrap();
        assert_eq!(measured(&fixture, GENERATION), Some(123));
        put(&fixture.path(), KEY, NEXT, 456).unwrap();
        assert_eq!(measured(&fixture, GENERATION), None);
        assert_eq!(measured(&fixture, NEXT), Some(456));
        put(&fixture.path(), KEY, NEXT, i64::MAX as u64).unwrap();
        assert_eq!(measured(&fixture, NEXT), Some(i64::MAX));
        let connection = fixture.connect();
        assert_eq!(identity(&connection).unwrap(), (APPLICATION_ID, VERSION));
        require_wal(&connection).unwrap();
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM track_sizes", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn invalid_values_do_not_create_or_change_database() {
        let fixture = Fixture::new();
        for (key, generation, size) in [
            ("", GENERATION, 1),
            ("a", GENERATION, 1),
            (
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                GENERATION,
                1,
            ),
            ("' OR 1=1 --", GENERATION, 1),
            (KEY, "bad", 1),
            (KEY, GENERATION, 0),
            (KEY, GENERATION, i64::MAX as u64 + 1),
        ] {
            assert!(put(&fixture.path(), key, generation, size).is_err());
        }
        assert!(!fixture.path().exists());
        assert!(put(&fixture.path(), KEY, GENERATION, 1).is_err());
        assert!(!fixture.path().exists());
        init(&fixture.path()).unwrap();
        put(&fixture.path(), KEY, GENERATION, 10).unwrap();
        assert!(put(&fixture.path(), KEY, NEXT, 0).is_err());
        assert_eq!(measured(&fixture, GENERATION), Some(10));
    }

    #[test]
    fn rejects_unrelated_wrong_version_and_modified_schema_without_mutation() {
        for schema in [
            "CREATE TABLE unrelated(value TEXT); INSERT INTO unrelated VALUES ('keep')",
            "PRAGMA application_id=1414678099; PRAGMA user_version=2",
            "PRAGMA application_id=1414678099; PRAGMA user_version=1; CREATE TABLE track_sizes(key TEXT PRIMARY KEY, generation TEXT NOT NULL, size INTEGER NOT NULL)",
        ] {
            let fixture = Fixture::new();
            let connection = fixture.connect();
            connection.execute_batch(schema).unwrap();
            connection.close().unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o600)).unwrap();
            }
            let before = fs::read(fixture.path()).unwrap();
            assert!(init(&fixture.path()).is_err());
            assert!(put(&fixture.path(), KEY, GENERATION, 1).is_err());
            assert_eq!(fs::read(fixture.path()).unwrap(), before);
            assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
        }
    }

    #[test]
    fn transaction_failure_rolls_back_changes() {
        let fixture = Fixture::new();
        init(&fixture.path()).unwrap();
        put(&fixture.path(), KEY, GENERATION, 10).unwrap();
        let connection = fixture.connect();
        let result: Result<(), String> = transaction(&connection, || {
            sql(
                connection.execute("UPDATE track_sizes SET size=20", []),
                "test update",
            )?;
            sql(
                connection.execute("INSERT INTO missing_table VALUES (1)", []),
                "injected failure",
            )?;
            Ok(())
        });
        assert!(result.unwrap_err().contains("injected failure"));
        assert!(connection.is_autocommit());
        assert_eq!(measured(&fixture, GENERATION), Some(10));
    }

    #[test]
    fn busy_writer_fails_within_bound_and_preserves_previous_value() {
        let fixture = Fixture::new();
        init(&fixture.path()).unwrap();
        put(&fixture.path(), KEY, GENERATION, 10).unwrap();
        let blocker = fixture.connect();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let start = Instant::now();
        let error = put(&fixture.path(), KEY, NEXT, 20).unwrap_err();
        assert!(error.contains("locked"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(3));
        blocker.execute_batch("ROLLBACK").unwrap();
        assert_eq!(measured(&fixture, GENERATION), Some(10));
        put(&fixture.path(), KEY, NEXT, 20).unwrap();
        assert_eq!(measured(&fixture, NEXT), Some(20));
    }

    #[test]
    fn rejects_plain_files_directories_and_extra_schema_objects() {
        let fixture = Fixture::new();
        fs::write(fixture.path(), b"not an sqlite database").unwrap();
        let before = fs::read(fixture.path()).unwrap();
        assert!(init(&fixture.path()).is_err());
        assert_eq!(fs::read(fixture.path()).unwrap(), before);
        assert!(init(&fixture.0).is_err());
        fs::remove_file(fixture.path()).unwrap();
        init(&fixture.path()).unwrap();
        fixture
            .connect()
            .execute_batch("CREATE VIEW extra AS SELECT * FROM track_sizes")
            .unwrap();
        assert!(init(&fixture.path()).is_err());
        assert!(put(&fixture.path(), KEY, GENERATION, 1).is_err());
    }

    #[test]
    fn reentrant_and_concurrent_empty_init_are_idempotent() {
        // Re-entering the empty-file initialization path on an already-initialized DB succeeds
        // and preserves existing rows, while an unrelated nonempty DB is still rejected.
        let fixture = Fixture::new();
        init(&fixture.path()).unwrap();
        put(&fixture.path(), KEY, GENERATION, 10).unwrap();
        let connection = open(&fixture.path()).unwrap();
        initialize_schema(&connection, true).unwrap();
        connection.close().unwrap();
        assert_eq!(measured(&fixture, GENERATION), Some(10));

        let unrelated = Fixture::new();
        let connection = unrelated.connect();
        connection
            .execute_batch("CREATE TABLE other(id INTEGER PRIMARY KEY)")
            .unwrap();
        connection.close().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(unrelated.path(), fs::Permissions::from_mode(0o600)).unwrap();
        }
        let connection = open(&unrelated.path()).unwrap();
        assert!(initialize_schema(&connection, true).is_err());
        connection.close().unwrap();

        // Concurrent init where a second caller observes the 0-byte file while the first
        // holds BEGIN IMMEDIATE and commits the valid trackfs schema.
        let racing = Fixture::new();
        let (absolute, empty) = private_path(&racing.path(), true).unwrap();
        assert!(empty);
        let first = open(&absolute).unwrap();
        first.execute_batch("BEGIN IMMEDIATE").unwrap();
        first.execute_batch(SCHEMA).unwrap();
        first
            .pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        first.pragma_update(None, "user_version", VERSION).unwrap();
        let target = racing.path();
        let handle = std::thread::spawn(move || init(&target));
        std::thread::sleep(Duration::from_millis(25));
        first.execute_batch("COMMIT").unwrap();
        first.close().unwrap();
        handle.join().unwrap().unwrap();
        put(&racing.path(), KEY, GENERATION, 77).unwrap();
        assert_eq!(measured(&racing, GENERATION), Some(77));
    }

    #[test]
    fn put_rejects_valid_schema_switched_to_delete_journal_mode() {
        let fixture = Fixture::new();
        init(&fixture.path()).unwrap();
        put(&fixture.path(), KEY, GENERATION, 10).unwrap();
        let connection = fixture.connect();
        let mode: String = connection
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("delete"), "{mode}");
        connection.close().unwrap();

        let error = put(&fixture.path(), KEY, NEXT, 20).unwrap_err();
        assert!(error.contains("WAL"), "{error}");
        assert_eq!(measured(&fixture, GENERATION), Some(10));
        assert_eq!(measured(&fixture, NEXT), None);

        init(&fixture.path()).unwrap();
        put(&fixture.path(), KEY, NEXT, 20).unwrap();
        assert_eq!(measured(&fixture, NEXT), Some(20));
    }

    #[cfg(unix)]
    #[test]
    fn private_file_permissions_and_symlink_rejection() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let fixture = Fixture::new();
        init(&fixture.path()).unwrap();
        assert_eq!(
            fs::metadata(fixture.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let link = fixture.0.join("link.sqlite");
        symlink(fixture.path(), &link).unwrap();
        assert!(init(&link).is_err());
        assert!(put(&link, KEY, GENERATION, 1).is_err());
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(init(&fixture.path()).is_err());
    }
}
