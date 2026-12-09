//! SQLite persistence. The whole outline is loaded once at launch; after that
//! the UI never touches the database: changes go to a background writer
//! thread that batches them into one transaction per ~200 ms.
//!
//! # Formats and migrations
//!
//! The database's format is its `PRAGMA user_version`, and `meta['min_reader']`
//! records the oldest format whose build can still read and write it. `BASELINE`
//! is the 1.0 format, and each entry of `MIGRATIONS` upgrades by one, so this
//! build writes `FORMAT = BASELINE + MIGRATIONS.len()`. [`open`] creates a new
//! database straight at `FORMAT` from `SCHEMA`, opens one at `FORMAT` as it
//! is, and upgrades one between `BASELINE` and `FORMAT`: it saves a copy as
//! `<db>.backup-v<format>-<millis>` (keeping the newest three), then runs the
//! missing migrations and sets `meta['min_reader']` and `user_version` in one
//! transaction. If the backup or any step fails, nothing is changed and [`open`]
//! returns the error. A database older than `BASELINE` (a 1.0 release
//! candidate's) is renamed to `<db>.old-<millis>` and a new one created; one
//! newer than `FORMAT` opens as it is when `meta['min_reader'] <= FORMAT`, and
//! is otherwise refused with [`OpenError::TooNew`] and left alone.
//!
//! To change the format (from 1.0 on, when `BASELINE` no longer changes):
//!
//! 1. Add `formats/v<N>.sql` for the new format and point `SCHEMA` at it: a
//!    new database never runs migrations. Never edit an already-released
//!    `formats/v*.sql` snapshot.
//! 2. Append one [`Migration`] to `MIGRATIONS` that turns a database of the
//!    previous format into exactly what the new `SCHEMA` creates (`ALTER
//!    TABLE`, `CREATE TABLE`/`INDEX`, and filling in data for existing rows).
//!    Mark `additive: true` only if older builds can keep reading and writing
//!    safely (new tables, indexes, or columns with defaults); otherwise
//!    `additive: false` advances `MIN_READER`. `additive_migrations_only_add`
//!    checks the layout side of that, but not meaning: a new column older
//!    builds would leave stale (like 5 → 6's sync clocks) still makes a step
//!    non-additive. It runs inside the upgrade's
//!    transaction: don't commit, don't set `user_version` or `min_reader`, and
//!    never edit or reorder earlier entries, which users' databases have
//!    already been through.
//! 3. Test it: `every_format_snapshot_upgrades_to_match_a_fresh_database`
//!    automatically upgrades every `formats/v*.sql` snapshot and checks its
//!    layout (`store/layout.rs`) against a fresh database. Also add a data
//!    test for the new step, and run `scripts/ci/check-formats.sh`, which also
//!    rejects `INSERT OR REPLACE`/`REPLACE INTO` in code that writes the
//!    database. The framework itself is tested in `store/migrate.rs`.
//! 4. Add a CHANGELOG entry: an upgrade is user-visible, since it leaves a
//!    backup beside the database (and if non-additive, older Flowies can't
//!    open the result).

mod blobs;
mod imports;
#[cfg(not(feature = "writer-thread"))]
mod inline_writer;
#[cfg(test)]
mod layout;
mod migrate;
#[cfg(feature = "writer-thread")]
mod writer;

use std::path::Path;

use rusqlite::{params, Connection};

use crate::hlc::{Clocks, Hlc};
use crate::tree::{Dirty, Node, NodeId};

pub use crate::imports::{ImportRecord, ImportState};
pub use blobs::{collect_unused_images, drop_blobs, image_names_in_use, load_blobs};
pub use imports::{load_bases, load_imports, write_import_batch};
#[cfg(not(feature = "writer-thread"))]
pub use inline_writer::Writer;
pub use migrate::{Migration, OpenError};
#[cfg(feature = "writer-thread")]
pub use writer::Writer;

const SCHEMA: &str = include_str!("formats/v6.sql");

/// Keys of the `meta` table: state of this device only, never synced (window,
/// scroll, the page shown, view options, device and tutorial ids). A key that
/// should follow the user to other devices goes in `PREFS` instead; user
/// content (like stars) goes on the nodes.
pub const LOCAL_META: &[&str] = &[
    "actor.app",
    "device",
    "hide_completed",
    "min_reader",
    "scroll",
    "sync.held",
    "sync.prefs",
    "sync.prefs_base",
    "sync.remote",
    "tutorial",
    "window",
    "zoom",
];

/// Keys of the `prefs` table: preferences that sync. Sync sends the whole table
/// as one `Prefs` record, last writer wins.
pub const PREFS: &[&str] = &["saved_searches", "templates"];

/// The 1.0 format, the oldest one Flowie upgrades: an older database is moved
/// aside, not converted. See the module docs.
const BASELINE: i64 = 5;

/// Upgrade steps: entry `i` takes a database from format `BASELINE + i` to
/// `BASELINE + i + 1`. Only ever appended to; see the module docs.
const MIGRATIONS: &[Migration] = &[Migration { additive: false, run: sync_columns }];

/// 5 → 6: what per-node sync keeps. Existing nodes get
/// empty clocks and `moved_from`, which load as clocks derived from `created`/`modified` and
/// as the parent.
fn sync_columns(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "ALTER TABLE nodes ADD COLUMN clocks BLOB NOT NULL DEFAULT x'';
         ALTER TABLE nodes ADD COLUMN moved_from BLOB NOT NULL DEFAULT x'';
         ALTER TABLE nodes ADD COLUMN extra TEXT NOT NULL DEFAULT '';
         ALTER TABLE nodes ADD COLUMN local_seq INTEGER NOT NULL DEFAULT 0;
         CREATE INDEX nodes_parent ON nodes(parent);
         CREATE INDEX nodes_local_seq ON nodes(local_seq);
         CREATE TABLE outbox (id BLOB PRIMARY KEY, dirty_mask INTEGER NOT NULL) WITHOUT ROWID;
         CREATE TABLE purged (id BLOB PRIMARY KEY, at BLOB NOT NULL) WITHOUT ROWID;
         CREATE TABLE sync_state (remote TEXT PRIMARY KEY, cursor BLOB, account TEXT);
         CREATE TABLE bases (id BLOB PRIMARY KEY, etag TEXT NOT NULL, record TEXT NOT NULL) WITHOUT ROWID;
         CREATE TABLE lost (id BLOB NOT NULL, field TEXT NOT NULL, value TEXT NOT NULL, at INTEGER NOT NULL);
         ALTER TABLE prefs ADD COLUMN at BLOB NOT NULL DEFAULT x'';",
    )
}

/// The format this build writes, kept in `PRAGMA user_version`.
pub const FORMAT: i64 = BASELINE + MIGRATIONS.len() as i64;

/// The oldest format whose build can still read and write a database created by
/// this build, kept in `meta['min_reader']`.
pub const MIN_READER: i64 = migrate::min_reader(BASELINE, MIGRATIONS);

impl rusqlite::ToSql for NodeId {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(rusqlite::types::ToSqlOutput::from(self.to_bytes().to_vec()))
    }
}

impl rusqlite::types::FromSql for NodeId {
    fn column_result(v: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        let b = v.as_blob()?;
        NodeId::from_bytes(b).ok_or(rusqlite::types::FromSqlError::InvalidBlobSize { expected_size: 16, blob_size: b.len() })
    }
}

/// Open the database at `path`, creating or upgrading it to `FORMAT` (see the
/// module docs).
pub fn open(path: &Path) -> Result<Connection, OpenError> {
    migrate::open(path, &migrate::Format { schema: SCHEMA, baseline: BASELINE, migrations: MIGRATIONS })
}

pub fn load(conn: &Connection) -> rusqlite::Result<(Vec<Node>, Vec<(String, String)>)> {
    let count: usize = conn.query_row("SELECT count(*) FROM nodes", [], |r| r.get::<_, i64>(0)).unwrap_or(0).max(0) as usize;
    let mut stmt = conn.prepare(
        "SELECT id, parent, rank, text, note, completed, collapsed, created, modified, kind, mirror, image, star, deleted_at,
                clocks, moved_from, extra FROM nodes",
    )?;
    let mut nodes = Vec::with_capacity(count);
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let id: NodeId = r.get(0)?;
        let parent: NodeId = r.get(1)?;
        let (created, modified): (i64, i64) = (r.get(7)?, r.get(8)?);
        let clocks_blob = r.get_ref(14)?.as_blob()?;
        let moved_from_blob = r.get_ref(15)?.as_blob()?;
        nodes.push(Node {
            id,
            parent,
            rank: r.get(2)?,
            text: r.get(3)?,
            note: r.get(4)?,
            completed: r.get::<_, i64>(5)? != 0,
            collapsed: r.get::<_, i64>(6)? != 0,
            created,
            modified,
            kind: crate::tree::BlockKind::from_u8(r.get::<_, i64>(9)? as u8),
            mirror: r.get(10)?,
            image: r.get(11)?,
            star: r.get(12)?,
            deleted_at: r.get(13)?,
            sync: crate::tree::NodeSync {
                clocks: Clocks::from_bytes(clocks_blob).unwrap_or_else(|| Clocks::derived(created, modified)),
                moved_from: NodeId::from_bytes(moved_from_blob).unwrap_or(parent),
                extra: r.get(16)?,
            },
        });
    }
    let mut stmt = conn.prepare("SELECT key, value FROM meta")?;
    let meta = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((nodes, meta))
}

/// The synced preferences (`PREFS`), each with when it was last written (the oldest clock
/// for one saved before Flowie kept clocks).
pub fn load_prefs(conn: &Connection) -> rusqlite::Result<Vec<(String, String, Hlc)>> {
    let mut stmt = conn.prepare("SELECT key, value, at FROM prefs")?;
    let prefs = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, Hlc::from_bytes(r.get_ref(2)?.as_blob()?).unwrap_or_default())))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(prefs)
}

pub fn write_pref(conn: &Connection, key: &str, value: &str, at: Hlc) -> rusqlite::Result<()> {
    let at_bytes = at.to_bytes();
    conn.execute(
        "INSERT INTO prefs (key, value, at) VALUES (?1, ?2, ?3) ON CONFLICT(key) DO UPDATE SET value=?2, at=?3",
        params![key, value, &at_bytes[..]],
    )?;
    Ok(())
}

/// Copy the database at `db` to `dest` as it is now (what the writer has saved), without
/// stopping the writer: a consistent snapshot, even mid-write. Fails if `dest` exists.
pub fn snapshot(db: &Path, dest: &Path) -> rusqlite::Result<()> {
    let conn = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.execute("VACUUM INTO ?1", params![dest.to_string_lossy()])?;
    Ok(())
}

/// Give the file back the space that deleted rows leave behind, when there is
/// enough of it to be worth rewriting the file: at least 1 MB and a quarter of
/// the pages. SQLite otherwise keeps freed pages for reuse and the file never
/// shrinks. Returns whether it ran. Not inside a transaction.
pub fn reclaim_free_pages(conn: &Connection) -> rusqlite::Result<bool> {
    let pragma = |name: &str| conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, i64>(0));
    let (free, total, page) = (pragma("freelist_count")?, pragma("page_count")?, pragma("page_size")?);
    if free * page < 1 << 20 || free * 4 < total {
        return Ok(false);
    }
    conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
    Ok(true)
}

/// What sync keeps between runs: the records waiting to be sent, the backend's version of
/// each record last seen (etag, `flowie_sync::NodeRecord` JSON), and where pulling left off
/// on each backend.
#[derive(Debug, Default)]
pub struct SyncRows {
    pub outbox: Vec<NodeId>,
    pub bases: Vec<(NodeId, String, String)>,
    pub cursors: Vec<(String, String)>,
    /// Conflict copies (`load_lost`).
    pub lost: Vec<(NodeId, String, String, i64)>,
}

pub fn load_sync(conn: &Connection) -> rusqlite::Result<SyncRows> {
    let mut stmt = conn.prepare("SELECT id FROM outbox")?;
    let outbox = stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let mut stmt = conn.prepare("SELECT id, etag, record FROM bases")?;
    let bases = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut stmt = conn.prepare("SELECT remote, cursor FROM sync_state WHERE cursor IS NOT NULL")?;
    let cursors = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))?
        .filter_map(|row| row.map(|(remote, c)| String::from_utf8(c).ok().map(|c| (remote, c))).transpose())
        .collect::<rusqlite::Result<_>>()?;
    Ok(SyncRows { outbox, bases, cursors, lost: load_lost(conn)? })
}

/// Conflict copies (`SyncWrite::Lost`), oldest first: node, field, the text that lost, and
/// when (ms).
pub fn load_lost(conn: &Connection) -> rusqlite::Result<Vec<(NodeId, String, String, i64)>> {
    let mut stmt = conn.prepare("SELECT id, field, value, at FROM lost ORDER BY at, rowid")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    rows.collect()
}

/// One change to what sync keeps (see [`SyncRows`]), saved by the writer in order with the
/// records.
#[derive(Debug, Clone, PartialEq)]
pub enum SyncWrite {
    /// Nothing of the record is left to send.
    Sent(NodeId),
    /// The backend's version of a record: etag and record JSON.
    Base(NodeId, String, String),
    /// Where pulling from a backend left off.
    Cursor { remote: String, cursor: String },
    /// Text in a node's field (`"text"` or `"note"`) that another device's edit won over.
    Lost { id: NodeId, field: String, value: String, at: i64 },
    /// A conflict copy dealt with: restored or dismissed.
    Unlost { id: NodeId, field: String, value: String, at: i64 },
    /// Records to send whole: every record, for a backend this outline hasn't synced with.
    Unsent(Vec<NodeId>),
    /// Pull from a backend from its beginning next time.
    ForgetCursor(String),
}

impl SyncWrite {
    /// Whether it touches no table a record write does (`outbox`, records, removals), so it
    /// can be written in the same transaction as records queued before or after it.
    pub fn commutes_with_records(&self) -> bool {
        matches!(
            self,
            SyncWrite::Base(..) | SyncWrite::Cursor { .. } | SyncWrite::Lost { .. } | SyncWrite::Unlost { .. } | SyncWrite::ForgetCursor(_)
        )
    }
}

pub fn write_sync(conn: &Connection, write: &SyncWrite) -> rusqlite::Result<()> {
    match write {
        SyncWrite::Sent(id) => conn.prepare_cached("DELETE FROM outbox WHERE id = ?1")?.execute(params![id]),
        SyncWrite::Lost { id, field, value, at } => {
            conn.execute("INSERT INTO lost (id, field, value, at) VALUES (?1, ?2, ?3, ?4)", params![id, field, value, at])
        }
        SyncWrite::Unlost { id, field, value, at } => conn.execute(
            "DELETE FROM lost WHERE rowid = (SELECT rowid FROM lost WHERE id = ?1 AND field = ?2 AND value = ?3 AND at = ?4 LIMIT 1)",
            params![id, field, value, at],
        ),
        SyncWrite::Base(id, etag, record) => conn
            .prepare_cached(
                "INSERT INTO bases (id, etag, record) VALUES (?1, ?2, ?3) ON CONFLICT(id) DO UPDATE SET etag = ?2, record = ?3",
            )?
            .execute(params![id, etag, record]),
        SyncWrite::Cursor { remote, cursor } => conn.execute(
            "INSERT INTO sync_state (remote, cursor) VALUES (?1, ?2) ON CONFLICT(remote) DO UPDATE SET cursor = ?2",
            params![remote, cursor.as_bytes()],
        ),
        SyncWrite::Unsent(ids) => {
            let mut stmt = conn.prepare_cached(
                "INSERT INTO outbox (id, dirty_mask) VALUES (?1, ?2) ON CONFLICT(id) DO UPDATE SET dirty_mask = dirty_mask | ?2",
            )?;
            for id in ids {
                stmt.execute(params![id, crate::hlc::ALL_REGS as i64])?;
            }
            Ok(ids.len())
        }
        SyncWrite::ForgetCursor(remote) => conn.execute("UPDATE sync_state SET cursor = NULL WHERE remote = ?1", params![remote]),
    }
    .map(drop)
}

/// The records removed for good, with when (`Tree::set_purged`).
pub fn load_purged(conn: &Connection) -> rusqlite::Result<Vec<(NodeId, Hlc)>> {
    let mut stmt = conn.prepare("SELECT id, at FROM purged")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, Hlc::from_bytes(r.get_ref(1)?.as_blob()?).unwrap_or_default())))?;
    rows.collect()
}

/// Save tree changes in one transaction: the records, removals, and what sync has to send.
pub fn write_batch(conn: &mut Connection, dirty: &Dirty, meta: &[(String, String)]) -> rusqlite::Result<()> {
    write_batch_with_sync(conn, dirty, meta, &[])
}

/// [`write_batch`], then sync writes that commute with it
/// ([`SyncWrite::commutes_with_records`]), in the same transaction.
pub fn write_batch_with_sync(conn: &mut Connection, dirty: &Dirty, meta: &[(String, String)], sync: &[SyncWrite]) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    write_nodes_tx(&tx, dirty, meta)?;
    for write in sync {
        write_sync(&tx, write)?;
    }
    tx.commit()
}

/// 1 shared `local_seq` param + 50 × 17 row params = 851 (well under SQLite's 999 param limit).
const NODES_UPSERT_CHUNK: usize = 50;
/// 1 shared `REMOVED` param + 200 × 2 row params = 401 (well under SQLite's 999 param limit).
const BATCH_CHUNK: usize = 200;

fn nodes_upsert_sql(rows: usize) -> String {
    use std::fmt::Write;
    let mut sql = String::from(
        "INSERT INTO nodes (id, parent, rank, text, note, completed, collapsed, created, modified, kind, mirror, image, star, deleted_at, clocks, moved_from, extra, local_seq) VALUES ",
    );
    for i in 0..rows {
        if i > 0 {
            sql.push(',');
        }
        let b = 2 + i * 17;
        let _ = write!(
            sql,
            "(?{},?{},?{},?{},?{},?{},?{},?{},?{},?{},?{},?{},?{},?{},?{},?{},?{},?1)",
            b,
            b + 1,
            b + 2,
            b + 3,
            b + 4,
            b + 5,
            b + 6,
            b + 7,
            b + 8,
            b + 9,
            b + 10,
            b + 11,
            b + 12,
            b + 13,
            b + 14,
            b + 15,
            b + 16,
        );
    }
    sql.push_str(
        " ON CONFLICT(id) DO UPDATE SET parent=excluded.parent, rank=excluded.rank, text=excluded.text, note=excluded.note, \
         completed=excluded.completed, collapsed=excluded.collapsed, modified=excluded.modified, kind=excluded.kind, \
         mirror=excluded.mirror, image=excluded.image, star=excluded.star, deleted_at=excluded.deleted_at, \
         clocks=excluded.clocks, moved_from=excluded.moved_from, extra=excluded.extra, local_seq=excluded.local_seq",
    );
    sql
}

fn delete_by_ids_sql(table: &str, rows: usize) -> String {
    use std::fmt::Write;
    let mut sql = format!("DELETE FROM {table} WHERE id IN (");
    for i in 0..rows {
        if i > 0 {
            sql.push(',');
        }
        let _ = write!(sql, "?{}", i + 1);
    }
    sql.push(')');
    sql
}

fn purged_upsert_sql(rows: usize) -> String {
    use std::fmt::Write;
    let mut sql = String::from("INSERT INTO purged (id, at) VALUES ");
    for i in 0..rows {
        if i > 0 {
            sql.push(',');
        }
        let b = 1 + i * 2;
        let _ = write!(sql, "(?{},?{})", b, b + 1);
    }
    sql.push_str(" ON CONFLICT(id) DO UPDATE SET at = excluded.at");
    sql
}

fn outbox_upsert_sql(rows: usize) -> String {
    use std::fmt::Write;
    let mut sql = String::from("INSERT INTO outbox (id, dirty_mask) VALUES ");
    for i in 0..rows {
        if i > 0 {
            sql.push(',');
        }
        let b = 2 + i * 2;
        let _ = write!(sql, "(?{},?{})", b, b + 1);
    }
    sql.push_str(
        " ON CONFLICT(id) DO UPDATE SET dirty_mask = CASE WHEN excluded.dirty_mask & ?1 != 0 THEN excluded.dirty_mask ELSE (dirty_mask & ~?1) | excluded.dirty_mask END",
    );
    sql
}

fn bind_node_row(
    stmt: &mut rusqlite::Statement<'_>,
    base: usize,
    n: &Node,
    clocks_buf: &mut [u8; treeloom::hlc::Clocks::<9>::MAX_ENCODED_LEN],
) -> rusqlite::Result<()> {
    let id = n.id.to_bytes();
    let parent = n.parent.to_bytes();
    let mirror = n.mirror.to_bytes();
    let moved_from = n.sync.moved_from.to_bytes();
    let clocks = n.sync.clocks.encode_into(clocks_buf);
    stmt.raw_bind_parameter(base, &id[..])?;
    stmt.raw_bind_parameter(base + 1, &parent[..])?;
    stmt.raw_bind_parameter(base + 2, &n.rank)?;
    stmt.raw_bind_parameter(base + 3, &n.text)?;
    stmt.raw_bind_parameter(base + 4, &n.note)?;
    stmt.raw_bind_parameter(base + 5, n.completed as i64)?;
    stmt.raw_bind_parameter(base + 6, n.collapsed as i64)?;
    stmt.raw_bind_parameter(base + 7, n.created)?;
    stmt.raw_bind_parameter(base + 8, n.modified)?;
    stmt.raw_bind_parameter(base + 9, n.kind.to_u8() as i64)?;
    stmt.raw_bind_parameter(base + 10, &mirror[..])?;
    stmt.raw_bind_parameter(base + 11, &n.image)?;
    stmt.raw_bind_parameter(base + 12, &n.star)?;
    stmt.raw_bind_parameter(base + 13, n.deleted_at)?;
    stmt.raw_bind_parameter(base + 14, clocks)?;
    stmt.raw_bind_parameter(base + 15, &moved_from[..])?;
    stmt.raw_bind_parameter(base + 16, &n.sync.extra)?;
    Ok(())
}

fn write_nodes_tx(tx: &rusqlite::Transaction<'_>, dirty: &Dirty, meta: &[(String, String)]) -> rusqlite::Result<()> {
    // Rows written together share one write order, after every earlier one.
    let seq: i64 = if dirty.upserts.is_empty() && dirty.collapsed.is_empty() {
        0
    } else {
        tx.query_row("SELECT ifnull(MAX(local_seq), 0) + 1 FROM nodes", [], |r| r.get(0))?
    };
    if !dirty.upserts.is_empty() {
        let mut upserts: Vec<&Node> = dirty.upserts.iter().collect();
        if upserts.len() > 1 {
            // Big-endian UUID order matches SQLite's WITHOUT ROWID primary-key B-Tree order.
            upserts.sort_by_key(|n| n.id);
        }
        let has_purged: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM purged LIMIT 1)", [], |r| r.get(0))?;
        let mut clocks_buf = [0u8; treeloom::hlc::Clocks::<9>::MAX_ENCODED_LEN];

        let (chunks, rem) = upserts.as_chunks::<NODES_UPSERT_CHUNK>();
        if !chunks.is_empty() {
            let batch_sql = nodes_upsert_sql(NODES_UPSERT_CHUNK);
            let mut batch_up = tx.prepare_cached(&batch_sql)?;
            for chunk in chunks {
                batch_up.raw_bind_parameter(1, seq)?;
                for (i, n) in chunk.iter().enumerate() {
                    bind_node_row(&mut batch_up, 2 + i * 17, n, &mut clocks_buf)?;
                }
                batch_up.raw_execute()?;
            }
        }
        if !rem.is_empty() {
            let single_sql = nodes_upsert_sql(1);
            let mut single_up = tx.prepare_cached(&single_sql)?;
            for n in rem {
                single_up.raw_bind_parameter(1, seq)?;
                bind_node_row(&mut single_up, 2, n, &mut clocks_buf)?;
                single_up.raw_execute()?;
            }
        }
        if has_purged {
            let (id_chunks, rem) = upserts.as_chunks::<BATCH_CHUNK>();
            if !id_chunks.is_empty() {
                let del_sql = delete_by_ids_sql("purged", BATCH_CHUNK);
                let mut batch_unpurge = tx.prepare_cached(&del_sql)?;
                for chunk in id_chunks {
                    for (i, n) in chunk.iter().enumerate() {
                        let id = n.id.to_bytes();
                        batch_unpurge.raw_bind_parameter(i + 1, &id[..])?;
                    }
                    batch_unpurge.raw_execute()?;
                }
            }
            if !rem.is_empty() {
                let mut unpurge = tx.prepare_cached("DELETE FROM purged WHERE id = ?1")?;
                for n in rem {
                    let id = n.id.to_bytes();
                    unpurge.execute(params![&id[..]])?;
                }
            }
        }
    }
    if !dirty.collapsed.is_empty() {
        let mut collapsed = dirty.collapsed.clone();
        if collapsed.len() > 1 {
            collapsed.sort_by_key(|(id, _)| *id);
        }
        let mut fold = tx.prepare_cached("UPDATE nodes SET collapsed = ?2, local_seq = ?3 WHERE id = ?1")?;
        for (id, is_collapsed) in collapsed {
            let id_bytes = id.to_bytes();
            fold.execute(params![&id_bytes[..], is_collapsed as i64, seq])?;
        }
    }
    if !dirty.removed.is_empty() {
        let mut removed: Vec<&(NodeId, Hlc)> = dirty.removed.iter().collect();
        if removed.len() > 1 {
            removed.sort_by_key(|(id, _)| *id);
        }
        let (chunks, rem) = removed.as_chunks::<BATCH_CHUNK>();
        if !chunks.is_empty() {
            let del_sql = delete_by_ids_sql("nodes", BATCH_CHUNK);
            let mut batch_del = tx.prepare_cached(&del_sql)?;
            let purge_sql = purged_upsert_sql(BATCH_CHUNK);
            let mut batch_purge = tx.prepare_cached(&purge_sql)?;
            for chunk in chunks {
                for (i, (id, at)) in chunk.iter().enumerate() {
                    let id_bytes = id.to_bytes();
                    let at_bytes = at.to_bytes();
                    batch_del.raw_bind_parameter(i + 1, &id_bytes[..])?;
                    let b = 1 + i * 2;
                    batch_purge.raw_bind_parameter(b, &id_bytes[..])?;
                    batch_purge.raw_bind_parameter(b + 1, &at_bytes[..])?;
                }
                batch_del.raw_execute()?;
                batch_purge.raw_execute()?;
            }
        }
        if !rem.is_empty() {
            let mut del = tx.prepare_cached("DELETE FROM nodes WHERE id = ?1")?;
            let mut purge = tx.prepare_cached(
                "INSERT INTO purged (id, at) VALUES (?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET at = excluded.at",
            )?;
            for (id, at) in rem {
                let id_bytes = id.to_bytes();
                let at_bytes = at.to_bytes();
                del.execute(params![&id_bytes[..]])?;
                purge.execute(params![&id_bytes[..], &at_bytes[..]])?;
            }
        }
    }
    if !dirty.unsent.is_empty() {
        let mut unsent: Vec<&(NodeId, u16)> = dirty.unsent.iter().collect();
        if unsent.len() > 1 {
            unsent.sort_by_key(|(id, _)| *id);
        }
        let removed_bit = crate::hlc::REMOVED as i64;
        let (chunks, rem) = unsent.as_chunks::<BATCH_CHUNK>();
        if !chunks.is_empty() {
            let batch_sql = outbox_upsert_sql(BATCH_CHUNK);
            let mut batch_outbox = tx.prepare_cached(&batch_sql)?;
            for chunk in chunks {
                batch_outbox.raw_bind_parameter(1, removed_bit)?;
                for (i, (id, mask)) in chunk.iter().enumerate() {
                    let id_bytes = id.to_bytes();
                    let b = 2 + i * 2;
                    batch_outbox.raw_bind_parameter(b, &id_bytes[..])?;
                    batch_outbox.raw_bind_parameter(b + 1, *mask as i64)?;
                }
                batch_outbox.raw_execute()?;
            }
        }
        if !rem.is_empty() {
            let single_sql = outbox_upsert_sql(1);
            let mut outbox = tx.prepare_cached(&single_sql)?;
            for (id, mask) in rem {
                let id_bytes = id.to_bytes();
                outbox.raw_bind_parameter(1, removed_bit)?;
                outbox.raw_bind_parameter(2, &id_bytes[..])?;
                outbox.raw_bind_parameter(3, *mask as i64)?;
                outbox.raw_execute()?;
            }
        }
    }
    if !meta.is_empty() {
        let mut m = tx.prepare_cached("INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=?2")?;
        for (key, value) in meta {
            m.execute(params![key, value])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::layout::Layout;
    use super::*;
    use crate::hlc::Clocks;
    use crate::tree::ROOT;

    /// Format 5 (1.0) as 1.0 created it. Never edit: users' databases are in this format.
    const V5_SCHEMA: &str = include_str!("formats/v5.sql");

    /// One `formats/v<N>.sql` file.
    struct Snapshot {
        version: i64,
        sql: String,
    }

    /// Every `formats/v*.sql` snapshot, oldest first.
    fn snapshots() -> Vec<Snapshot> {
        let formats_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/store/formats");
        let mut snapshots = Vec::new();
        for entry in std::fs::read_dir(&formats_dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            let version = name.strip_prefix('v').and_then(|s| s.strip_suffix(".sql")).and_then(|s| s.parse::<i64>().ok());
            let Some(version) = version else { panic!("unexpected file in store/formats: {name}") };
            snapshots.push(Snapshot { version, sql: std::fs::read_to_string(&path).unwrap() });
        }
        snapshots.sort_by_key(|snapshot| snapshot.version);
        snapshots
    }

    /// The layout of a database created by `sql`.
    fn layout_of(sql: &str) -> Layout {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(sql).unwrap();
        Layout::read(&conn).unwrap()
    }

    #[test]
    fn there_is_one_snapshot_per_format_and_schema_is_the_newest() {
        let snapshots = snapshots();
        let mut versions = Vec::new();
        for snapshot in &snapshots {
            versions.push(snapshot.version);
        }
        let expected: Vec<i64> = (BASELINE..=FORMAT).collect();
        assert_eq!(versions, expected, "store/formats must hold one snapshot per format from BASELINE to FORMAT");
        assert_eq!(SCHEMA, snapshots.last().unwrap().sql, "SCHEMA must be formats/v{FORMAT}.sql");
    }

    #[test]
    fn every_format_snapshot_upgrades_to_match_a_fresh_database() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = Layout::read(&open(&dir.path().join("fresh.sqlite")).unwrap()).unwrap();

        for snapshot in snapshots() {
            let version = snapshot.version;
            let db_path = dir.path().join(format!("from-v{version}.sqlite"));
            {
                let conn = Connection::open(&db_path).unwrap();
                conn.execute_batch(&snapshot.sql).unwrap();
                conn.pragma_update(None, "user_version", version).unwrap();
            }
            let conn = open(&db_path).unwrap();
            let actual_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(actual_version, FORMAT, "v{version} did not upgrade to FORMAT");
            if version < FORMAT {
                let min_reader: String = conn.query_row("SELECT value FROM meta WHERE key = 'min_reader'", [], |r| r.get(0)).unwrap();
                assert_eq!(min_reader, MIN_READER.to_string(), "v{version} did not set min_reader");
            }
            let differences = Layout::read(&conn).unwrap().differences(&fresh);
            assert!(differences.is_empty(), "database upgraded from v{version} differs from a fresh database:\n{}", differences.join("\n"));
        }
    }

    #[test]
    fn additive_migrations_only_add() {
        let snapshots = snapshots();
        for (i, migration) in MIGRATIONS.iter().enumerate() {
            if !migration.additive {
                continue;
            }
            let (old, new) = (&snapshots[i], &snapshots[i + 1]);
            let problems = layout_of(&new.sql).additive_problems(&layout_of(&old.sql));
            assert!(
                problems.is_empty(),
                "the migration from v{} to v{} is marked additive, but older builds can't safely write the result:\n{}",
                old.version,
                new.version,
                problems.join("\n")
            );
        }
    }

    #[test]
    fn conflict_copies_are_kept_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("flowie.sqlite")).unwrap();
        let id = NodeId::random();
        for (value, at) in [("first", 5), ("second", 9)] {
            write_sync(&conn, &SyncWrite::Lost { id, field: "text".into(), value: value.into(), at }).unwrap();
        }
        let lost = load_lost(&conn).unwrap();
        assert_eq!(lost, [(id, "text".into(), "first".into(), 5), (id, "text".into(), "second".into(), 9)]);
        write_sync(&conn, &SyncWrite::Unlost { id, field: "text".into(), value: "first".into(), at: 5 }).unwrap();
        assert_eq!(load_lost(&conn).unwrap(), [(id, "text".into(), "second".into(), 9)]);
    }

    #[test]
    fn a_snapshot_copies_what_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let (db, copy) = (dir.path().join("flowie.sqlite"), dir.path().join("copy.sqlite"));
        let mut conn = open(&db).unwrap();
        let node = Node::new(NodeId::random(), ROOT, crate::rank::between(None, None));
        write_batch(&mut conn, &Dirty { upserts: vec![node.clone()], ..Dirty::default() }, &[]).unwrap();
        snapshot(&db, &copy).unwrap();
        let (nodes, _) = load(&open(&copy).unwrap()).unwrap();
        assert_eq!(nodes, [node]);
        assert!(snapshot(&db, &copy).is_err(), "never over an existing file");
    }

    #[test]
    fn a_1_0_database_upgrades_to_what_sync_keeps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flowie.sqlite");
        let (id, child) = (NodeId::random(), NodeId::random());
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(V5_SCHEMA).unwrap();
            for (n, parent, text) in [(id, ROOT, "a"), (child, id, "b")] {
                conn.execute(
                    "INSERT INTO nodes (id, parent, rank, text, created, modified, mirror) VALUES (?1, ?2, 'a0', ?3, 1000, 2000, ?4)",
                    params![n, parent, text, ROOT],
                )
                .unwrap();
            }
            conn.pragma_update(None, "user_version", 5).unwrap();
        }

        let conn = open(&path).unwrap();
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, FORMAT);
        let min_reader: String = conn.query_row("SELECT value FROM meta WHERE key = 'min_reader'", [], |r| r.get(0)).unwrap();
        assert_eq!(min_reader, MIN_READER.to_string());
        let fresh = open(&dir.path().join("fresh.sqlite")).unwrap();
        let differences = Layout::read(&conn).unwrap().differences(&Layout::read(&fresh).unwrap());
        assert!(differences.is_empty(), "the upgrade builds what a new database has:\n{}", differences.join("\n"));

        // Old rows get clocks from their times, and their own parent as the one moved from.
        let (nodes, _) = load(&conn).unwrap();
        let loaded = nodes.iter().find(|n| n.id == child).unwrap();
        assert_eq!(loaded.text, "b");
        assert_eq!(loaded.sync.clocks, Clocks::derived(1000, 2000));
        assert_eq!(loaded.sync.moved_from, id);
        assert_eq!(loaded.sync.extra, "");

        // What sync keeps is saved and read back as it was.
        let mut edited = loaded.clone();
        edited.sync.clocks.set(crate::hlc::Reg::Text, crate::hlc::Hlc { wall: 3000, counter: 2, actor: 9 });
        edited.sync.moved_from = ROOT;
        edited.sync.extra = r#"{"future":1}"#.into();
        let mut conn = conn;
        write_batch(&mut conn, &Dirty { upserts: vec![edited.clone()], ..Dirty::default() }, &[]).unwrap();
        let (nodes, _) = load(&conn).unwrap();
        assert_eq!(nodes.iter().find(|n| n.id == child), Some(&edited));
    }

    #[test]
    fn a_batch_saves_removals_and_the_outbox_with_the_records() {
        use crate::hlc::{Reg, REMOVED};
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open(&dir.path().join("flowie.sqlite")).unwrap();
        let (a, b) = (Node::new(NodeId::random(), ROOT, "a0".into()), Node::new(NodeId::random(), ROOT, "a1".into()));
        let gone = Hlc { wall: 50, counter: 1, actor: 7 };
        let outbox = |conn: &Connection| -> Vec<(NodeId, i64)> {
            let mut stmt = conn.prepare("SELECT id, dirty_mask FROM outbox ORDER BY id").unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
        };
        let seq = |conn: &Connection, id: NodeId| -> i64 {
            conn.query_row("SELECT local_seq FROM nodes WHERE id = ?1", params![id], |r| r.get(0)).unwrap()
        };

        let first = Dirty {
            upserts: vec![a.clone(), b.clone()],
            unsent: vec![(a.id, Reg::Text.bit()), (b.id, Reg::Text.bit())],
            ..Dirty::default()
        };
        write_batch(&mut conn, &first, &[]).unwrap();
        assert_eq!(seq(&conn, a.id), seq(&conn, b.id), "one batch, one place in the write order");
        // Later changes add bits; a removal replaces them and leaves a tombstone.
        let second = Dirty {
            upserts: vec![a.clone()],
            removed: vec![(b.id, gone)],
            unsent: vec![(a.id, Reg::Position.bit()), (b.id, REMOVED)],
            ..Dirty::default()
        };
        write_batch(&mut conn, &second, &[]).unwrap();
        assert!(seq(&conn, a.id) > 1);
        let mut expected = vec![(a.id, (Reg::Text.bit() | Reg::Position.bit()) as i64), (b.id, REMOVED as i64)];
        expected.sort();
        assert_eq!(outbox(&conn), expected);
        assert_eq!(load_purged(&conn).unwrap(), [(b.id, gone)]);
        assert_eq!(load(&conn).unwrap().0.len(), 1);

        // A record written again leaves the tombstones, and its outbox bits start over.
        let back = Dirty { upserts: vec![b.clone()], unsent: vec![(b.id, crate::hlc::ALL_REGS)], ..Dirty::default() };
        write_batch(&mut conn, &back, &[]).unwrap();
        assert!(load_purged(&conn).unwrap().is_empty());
        assert!(outbox(&conn).contains(&(b.id, crate::hlc::ALL_REGS as i64)));
    }

    #[test]
    fn writes_preserve_unknown_columns_on_every_table() {
        use crate::hlc::Reg;
        use crate::images::BlobInfo;

        let dir = tempfile::tempdir().unwrap();
        let mut conn = open(&dir.path().join("flowie.sqlite")).unwrap();

        let mut tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for table in &tables {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN future TEXT NOT NULL DEFAULT ''")).unwrap();
        }
        let mark = |conn: &Connection, table: &str| {
            conn.execute(&format!("UPDATE {table} SET future = 'keep'"), []).unwrap();
        };
        let futures = |conn: &Connection, table: &str| -> Vec<String> {
            conn.prepare(&format!("SELECT future FROM {table} ORDER BY rowid"))
                .unwrap_or_else(|_| conn.prepare(&format!("SELECT future FROM {table}")).unwrap())
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };

        let mut tested = Vec::new();

        // nodes, outbox, purged, meta
        let mut node = Node::new(NodeId::random(), ROOT, "a0".into());
        node.text = "v1".into();
        let gone_id = NodeId::random();
        let t1 = Hlc { wall: 10, counter: 0, actor: 1 };
        let t2 = Hlc { wall: 20, counter: 0, actor: 1 };
        write_batch(
            &mut conn,
            &Dirty {
                upserts: vec![node.clone()],
                removed: vec![(gone_id, t1)],
                unsent: vec![(node.id, Reg::Text.bit())],
                ..Dirty::default()
            },
            &[("zoom".into(), "0".into())],
        )
        .unwrap();
        for table in ["nodes", "outbox", "purged", "meta"] {
            mark(&conn, table);
        }
        node.text = "v2".into();
        write_batch(
            &mut conn,
            &Dirty {
                upserts: vec![node.clone()],
                removed: vec![(gone_id, t2)],
                unsent: vec![(node.id, Reg::Note.bit())],
                ..Dirty::default()
            },
            &[("zoom".into(), "1".into())],
        )
        .unwrap();
        for table in ["nodes", "outbox", "purged", "meta"] {
            let values = futures(&conn, table);
            assert!(!values.is_empty() && values.iter().all(|v| v == "keep"), "{table} lost extra column: {values:?}");
            tested.push(table.to_string());
        }
        assert_eq!(load(&conn).unwrap().0[0].text, "v2");
        assert_eq!(load_purged(&conn).unwrap(), [(gone_id, t2)]);

        // collapsed-only update on nodes preserves unknown columns and advances local_seq
        let seq_before: i64 = conn.query_row("SELECT local_seq FROM nodes WHERE id = ?1", params![node.id], |r| r.get(0)).unwrap();
        write_batch(&mut conn, &Dirty { collapsed: vec![(node.id, true)], ..Dirty::default() }, &[]).unwrap();
        let node_futures = futures(&conn, "nodes");
        assert!(!node_futures.is_empty() && node_futures.iter().all(|v| v == "keep"), "nodes lost extra column on fold: {node_futures:?}");
        let loaded_after_fold = &load(&conn).unwrap().0[0];
        assert!(loaded_after_fold.collapsed && loaded_after_fold.text == "v2");
        let seq_after: i64 = conn.query_row("SELECT local_seq FROM nodes WHERE id = ?1", params![node.id], |r| r.get(0)).unwrap();
        assert!(seq_after > seq_before);

        // prefs
        write_pref(&conn, "saved_searches", "a", t1).unwrap();
        mark(&conn, "prefs");
        write_pref(&conn, "saved_searches", "b", t2).unwrap();
        assert_eq!(futures(&conn, "prefs"), ["keep"], "prefs lost extra column");
        assert_eq!(load_prefs(&conn).unwrap()[0].1, "b");
        tested.push("prefs".into());

        // bases, sync_state, lost
        write_sync(&conn, &SyncWrite::Base(node.id, "e1".into(), "{}".into())).unwrap();
        mark(&conn, "bases");
        write_sync(&conn, &SyncWrite::Base(node.id, "e2".into(), r#"{"v":2}"#.into())).unwrap();
        assert_eq!(futures(&conn, "bases"), ["keep"], "bases lost extra column");
        tested.push("bases".into());

        write_sync(&conn, &SyncWrite::Cursor { remote: "self".into(), cursor: "c1".into() }).unwrap();
        mark(&conn, "sync_state");
        write_sync(&conn, &SyncWrite::Cursor { remote: "self".into(), cursor: "c2".into() }).unwrap();
        assert_eq!(futures(&conn, "sync_state"), ["keep"], "sync_state lost extra column");
        tested.push("sync_state".into());

        write_sync(&conn, &SyncWrite::Lost { id: node.id, field: "text".into(), value: "old".into(), at: 1 }).unwrap();
        mark(&conn, "lost");
        write_sync(&conn, &SyncWrite::Lost { id: node.id, field: "text".into(), value: "older".into(), at: 2 }).unwrap();
        assert_eq!(futures(&conn, "lost"), ["keep", ""], "lost modified existing row's extra column");
        tested.push("lost".into());

        // blobs
        let blob = BlobInfo { name: "abc.png".into(), mime: "image/png".into(), width: 10, height: 10, size: 42 };
        blobs::write_blob(&conn, &blob).unwrap();
        mark(&conn, "blobs");
        blobs::write_blob(&conn, &BlobInfo { size: 99, ..blob }).unwrap();
        assert_eq!(futures(&conn, "blobs"), ["keep"], "blobs lost extra column");
        assert_eq!(load_blobs(&conn).unwrap()[0].size, 99);
        tested.push("blobs".into());

        // imports, import_bases (update preserves extra columns on surviving rows and drops removed ones)
        let (root, base_keep, base_drop) = (NodeId::random(), NodeId::random(), NodeId::random());
        let mut record = ImportRecord {
            root,
            package_id: "pkg".into(),
            title: "v1".into(),
            author_id: "a".into(),
            author_name: "Alice".into(),
            exported_at: 1,
            imported_at: 2,
            seen_at: None,
            source_ids: vec![(root, root)],
        };
        let state = ImportState {
            roots: vec![root],
            records: vec![record.clone()],
            bases: vec![(base_keep, root, "h1".into()), (base_drop, root, "h2".into())],
        };
        write_import_batch(&mut conn, &Dirty::default(), &state).unwrap();
        mark(&conn, "imports");
        mark(&conn, "import_bases");
        record.title = "v2".into();
        record.seen_at = Some(5);
        let updated = ImportState { roots: vec![root], records: vec![record.clone()], bases: vec![(base_keep, root, "h1-updated".into())] };
        write_import_batch(&mut conn, &Dirty::default(), &updated).unwrap();
        assert_eq!(futures(&conn, "imports"), ["keep"], "imports lost extra column");
        assert_eq!(futures(&conn, "import_bases"), ["keep"], "import_bases lost extra column");
        assert_eq!(load_imports(&conn).unwrap(), [record]);
        assert_eq!(load_bases(&conn, &[root]).unwrap(), [(base_keep, root, "h1-updated".into())]);
        // Undoing the import still removes both rows.
        imports::save_import_state(&mut conn, &ImportState { roots: vec![root], records: vec![], bases: vec![] }).unwrap();
        assert!(load_imports(&conn).unwrap().is_empty());
        assert!(load_bases(&conn, &[root]).unwrap().is_empty());
        tested.push("imports".into());
        tested.push("import_bases".into());

        tables.sort();
        tested.sort();
        assert_eq!(tested, tables, "every table in the schema must be covered by the extra-column test");
    }

    #[test]
    fn batched_write_roundtrips_and_preserves_unknown_columns() {
        use crate::hlc::{Reg, REMOVED};
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open(&dir.path().join("flowie.sqlite")).unwrap();
        for table in ["nodes", "outbox", "purged"] {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN future TEXT NOT NULL DEFAULT ''")).unwrap();
        }
        // Exceed both NODES_UPSERT_CHUNK (50) and BATCH_CHUNK (200).
        let n_rows = 235;
        let ranks = crate::rank::n_between(None, None, n_rows);
        let mut nodes: Vec<Node> = ranks
            .into_iter()
            .enumerate()
            .map(|(i, rank)| {
                let mut n = Node::new(NodeId::random(), ROOT, rank);
                n.text = format!("row {i}");
                n.sync.clocks = Clocks::new(Hlc { wall: 100 + i as u64, counter: 0, actor: 1 });
                n
            })
            .collect();
        let unsent: Vec<(NodeId, u16)> = nodes.iter().map(|n| (n.id, Reg::Text.bit())).collect();
        write_batch(&mut conn, &Dirty { upserts: nodes.clone(), unsent, ..Dirty::default() }, &[]).unwrap();

        conn.execute("UPDATE nodes SET future = 'keep'", []).unwrap();
        conn.execute("UPDATE outbox SET future = 'keep'", []).unwrap();

        // Update all rows via batched upsert + outbox bit merge.
        for (i, n) in nodes.iter_mut().enumerate() {
            n.text = format!("updated {i}");
        }
        let unsent2: Vec<(NodeId, u16)> = nodes.iter().map(|n| (n.id, Reg::Note.bit())).collect();
        write_batch(&mut conn, &Dirty { upserts: nodes.clone(), unsent: unsent2, ..Dirty::default() }, &[]).unwrap();

        let (mut loaded, _) = load(&conn).unwrap();
        loaded.sort_by_key(|n| n.id);
        let mut expected = nodes.clone();
        expected.sort_by_key(|n| n.id);
        assert_eq!(loaded, expected);
        let node_futures: Vec<String> =
            conn.prepare("SELECT future FROM nodes").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert!(node_futures.iter().all(|v| v == "keep"));
        let outbox_masks: Vec<i64> =
            conn.prepare("SELECT dirty_mask FROM outbox").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(outbox_masks.len(), n_rows);
        assert!(outbox_masks.iter().all(|&m| m == (Reg::Text.bit() | Reg::Note.bit()) as i64));

        // Batched remove + purged upsert.
        let gone_at = Hlc { wall: 999, counter: 1, actor: 2 };
        let removed: Vec<(NodeId, Hlc)> = nodes.iter().map(|n| (n.id, gone_at)).collect();
        let unsent_del: Vec<(NodeId, u16)> = nodes.iter().map(|n| (n.id, REMOVED)).collect();
        write_batch(&mut conn, &Dirty { removed, unsent: unsent_del, ..Dirty::default() }, &[]).unwrap();
        assert!(load(&conn).unwrap().0.is_empty());
        assert_eq!(load_purged(&conn).unwrap().len(), n_rows);

        // Re-inserting unpurges via batched DELETE FROM purged.
        write_batch(&mut conn, &Dirty { upserts: nodes.clone(), ..Dirty::default() }, &[]).unwrap();
        assert!(load_purged(&conn).unwrap().is_empty());
        assert_eq!(load(&conn).unwrap().0.len(), n_rows);
    }
}
