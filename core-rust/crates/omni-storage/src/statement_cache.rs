//! The profile's database connection, with every statement compiled once and kept.
//!
//! The queue and mesh ticks ask the same few dozen questions every second or three, day and night, and
//! SQLite's work for a small lookup is mostly compiling its text. `rusqlite::Connection::query_row`
//! and `execute` compile it anew at each call.

use std::ops::{Deref, DerefMut};

use rusqlite::{CachedStatement, Connection, Params, Result, Row};

/// More than the statements one tick runs. A kept one costs some kilobytes, and a statement whose text
/// is put together at run time only pushes out the least used.
const KEPT_STATEMENTS: usize = 128;

/// A [`Connection`] whose `prepare`, `query_row` and `execute` go through its statement cache;
/// everything else is the connection's own.
pub(crate) struct CachingConnection(Connection);

impl CachingConnection {
    pub(crate) fn new(connection: Connection) -> Self {
        connection.set_prepared_statement_cache_capacity(KEPT_STATEMENTS);
        Self(connection)
    }

    pub(crate) fn prepare(&self, sql: &str) -> Result<CachedStatement<'_>> {
        self.0.prepare_cached(sql)
    }

    pub(crate) fn query_row<T, P, F>(&self, sql: &str, params: P, read: F) -> Result<T>
    where
        P: Params,
        F: FnOnce(&Row<'_>) -> Result<T>,
    {
        self.0.prepare_cached(sql)?.query_row(params, read)
    }

    pub(crate) fn execute<P: Params>(&self, sql: &str, params: P) -> Result<usize> {
        self.0.prepare_cached(sql)?.execute(params)
    }
}

impl Deref for CachingConnection {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.0
    }
}

impl DerefMut for CachingConnection {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A kept statement sees rows and columns that came after it was compiled, and does not hold its
    /// table: a migration may drop it.
    #[test]
    fn a_kept_statement_follows_the_table_it_reads() {
        let db = CachingConnection::new(Connection::open_in_memory().unwrap());
        db.execute_batch("CREATE TABLE t (a INTEGER); INSERT INTO t VALUES (1);").unwrap();
        let sum = || db.query_row("SELECT SUM(a) FROM t", [], |row| row.get::<_, i64>(0));
        assert_eq!(sum().unwrap(), 1);
        db.execute("INSERT INTO t VALUES (?1)", [2]).unwrap();
        assert_eq!(sum().unwrap(), 3);
        assert_eq!(db.prepare("SELECT * FROM t").unwrap().column_count(), 1);
        db.execute_batch("ALTER TABLE t ADD COLUMN b INTEGER").unwrap();
        let columns = db.query_row("SELECT * FROM t", [], |row| Ok(row.as_ref().column_count()));
        assert_eq!(columns.unwrap(), 2);
        db.execute_batch("DROP TABLE t").unwrap();
        assert!(sum().is_err());
    }
}
