//! The profile's database connection, with every statement compiled once and kept.
//!
//! The queue and mesh ticks ask the same few dozen questions every second or three, day and night, and
//! SQLite's work for a small lookup is mostly compiling its text. `rusqlite::Connection::query_row`
//! and `execute` compile it anew at each call.

use std::cell::Cell;
use std::ops::{Deref, DerefMut};

use rusqlite::{CachedStatement, Connection, Params, Result, Row};

/// More than the statements one tick runs. A kept one costs some kilobytes, and a statement whose text
/// is put together at run time only pushes out the least used.
const KEPT_STATEMENTS: usize = 128;

/// A [`Connection`] whose `prepare`, `query_row` and `execute` go through its statement cache;
/// everything else is the connection's own.
///
/// It also tells [`crate::change_signal`] of every write once it is committed.
pub(crate) struct CachingConnection {
    connection: Connection,
    /// `Connection::total_changes` as of the last look: more now means rows were written.
    told: Cell<u64>,
}

impl CachingConnection {
    pub(crate) fn new(connection: Connection) -> Self {
        connection.set_prepared_statement_cache_capacity(KEPT_STATEMENTS);
        Self { connection, told: Cell::new(0) }
    }

    /// Tell of rows written since the last look, unless a transaction still holds them back.
    fn tell(&self) {
        if self.connection.is_autocommit() {
            let total = self.connection.total_changes();
            if self.told.replace(total) != total {
                crate::change_signal::changed();
            }
        }
    }

    pub(crate) fn prepare(&self, sql: &str) -> Result<CachedStatement<'_>> {
        self.connection.prepare_cached(sql)
    }

    pub(crate) fn query_row<T, P, F>(&self, sql: &str, params: P, read: F) -> Result<T>
    where
        P: Params,
        F: FnOnce(&Row<'_>) -> Result<T>,
    {
        let row = self.connection.prepare_cached(sql)?.query_row(params, read);
        self.tell();
        row
    }

    pub(crate) fn execute<P: Params>(&self, sql: &str, params: P) -> Result<usize> {
        let rows = self.connection.prepare_cached(sql)?.execute(params);
        self.tell();
        rows
    }

    pub(crate) fn execute_batch(&self, sql: &str) -> Result<()> {
        let done = self.connection.execute_batch(sql);
        self.tell();
        done
    }
}

impl Deref for CachingConnection {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.connection
    }
}

impl DerefMut for CachingConnection {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.connection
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

    /// Whoever waits is woken once the rows can be read, not while a transaction holds them back,
    /// and not by a look. The signal is the process's, so other tests move it too: what this
    /// connection told of is read from its own mark.
    #[test]
    fn a_write_is_told_of_after_its_commit() {
        let db = CachingConnection::new(Connection::open_in_memory().unwrap());
        db.execute_batch("CREATE TABLE t (a INTEGER)").unwrap();
        let (untold, before) = (db.told.get(), crate::change_signal::wait(0, std::time::Duration::ZERO));
        db.execute_batch("BEGIN IMMEDIATE TRANSACTION").unwrap();
        db.execute("INSERT INTO t VALUES (?1)", [1]).unwrap();
        assert_eq!(db.told.get(), untold, "not committed yet");
        db.execute_batch("COMMIT").unwrap();
        let told = db.told.get();
        assert!(told > untold);
        assert!(crate::change_signal::wait(before, std::time::Duration::from_secs(5)) > before);
        db.query_row("SELECT SUM(a) FROM t", [], |row| row.get::<_, i64>(0)).unwrap();
        db.execute("UPDATE t SET a = 5 WHERE a = 7", []).unwrap();
        assert_eq!(db.told.get(), told, "nothing was written");
    }
}
