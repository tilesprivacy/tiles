//! Core Database Handling
//!
//! Uses sqlite as the underlying database
//!

use std::{
    env, fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use log::info;
use tokio_rusqlite::rusqlite::Connection;

use crate::{
    core::account::{create_and_save_passkey, get_passkey, get_random_bytes_32},
    utils::config::{ConfigProvider, DefaultProvider, get_app_name},
};
use rusqlite_migration::{M, Migrations};

#[derive(Debug)]
pub enum DBTYPE {
    COMMON,
    CHAT,
}

pub struct Dbconn {
    pub chat: Connection,
    pub common: Connection,
}

pub struct DbconnAsync {
    pub chat: tokio_rusqlite::Connection,
    pub common: tokio_rusqlite::Connection,
}

impl DbconnAsync {
    pub fn from(db_conn: Dbconn) -> Self {
        Self {
            chat: db_conn.chat.into(),
            common: db_conn.common.into(),
        }
    }
}
// DEFINE MIGRATIONS

const COMMON_MIGRATION_ARRAY: &[M] = &[
    M::up(
        "CREATE TABLE IF NOT EXISTS users (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            username TEXT NOT NULL,
            active_profile INTEGER NOT NULL DEFAULT 0 CHECK (active_profile IN (0,1)),
            account_type TEXT NOT NULL,
            root INTEGER NOT NULL DEFAULT 0 CHECK (root IN (0,1)),
            created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            UNIQUE(account_type, user_id)
        );
        ",
    ),
    M::up(
        "CREATE TABLE IF NOT EXISTS atproto_auth_data(
            key TEXT PRIMARY KEY,
            session TEXT ,
            state TEXT,
            is_logged_in INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            handle TEXT NOT NULL
        )",
    ),
    M::up(
        "CREATE TABLE IF NOT EXISTS tokens(
            id TEXT PRIMARY KEY,
            did TEXT NOT NULL,
            token TEXT NOT NULL,
            cid TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            type TEXT NOT NULL
        );
        CREATE INDEX idx_tokens_did ON tokens(did);
        ",
    ),
    M::up(
        "CREATE TABLE IF NOT EXISTS licenses(
                key TEXT PRIMARY KEY,
                polar_status TEXT NOT NULL,
                active INTEGER NOT NULL,
                activation_id TEXT NOT NULL,
                created_at  INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
        )",
    ),
    M::up(
        "ALTER TABLE tokens ADD COLUMN aud_did TEXT;
        ALTER TABLE tokens ADD COLUMN nickname TEXT;
        CREATE UNIQUE INDEX did_aud_type ON tokens(did, aud_did) where type = 'linked';",
    ),
    // need to make username NOT NULL
    M::up(
        "
         CREATE TABLE IF NOT EXISTS users_new (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            username TEXT,
            active_profile INTEGER NOT NULL DEFAULT 0 CHECK (active_profile IN (0,1)),
            account_type TEXT NOT NULL,
            root INTEGER NOT NULL DEFAULT 0 CHECK (root IN (0,1)),
            created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            UNIQUE(account_type, user_id)
        );
        INSERT INTO users_new (id, user_id, username, active_profile, account_type, root, created_at, updated_at) SELECT id, user_id, username, active_profile, account_type, root, created_at, updated_at from users;
        DROP TABLE users;
        ALTER TABLE users_new RENAME TO users;
        CREATE UNIQUE INDEX user_id_unique_idx ON users(user_id);
        CREATE UNIQUE INDEX user_name_unique_idx ON users(username);
        ",
    ),
    M::up(
        "DROP TABLE licenses;
        CREATE TABLE licenses (
            issuer TEXT NOT NULL,
            did TEXT NOT NULL,
            token TEXT NOT NULL,
            keys TEXT NOT NULL, -- issuer's public keys for offline signature verification
            PRIMARY KEY (issuer, did)
        );",
    )
    .down(
        "DROP TABLE licenses;
        CREATE TABLE licenses (
            key TEXT PRIMARY KEY,
            polar_status TEXT NOT NULL,
            active INTEGER NOT NULL,
            activation_id TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );",
    ),
    // keep the generation even when the grant is gone
    M::up(
        "CREATE TABLE license_generations (
            issuer TEXT NOT NULL,
            did TEXT NOT NULL,
            generation INTEGER NOT NULL,
            PRIMARY KEY (issuer, did)
        );",
    )
    .down("DROP TABLE license_generations;"),
];

pub(in crate::core) const COMMON_MIGRATIONS: Migrations =
    Migrations::from_slice(COMMON_MIGRATION_ARRAY);

const CHATS_MIGRATION_ARRAY: &[M] = &[
    M::up(
        "CREATE TABLE IF NOT EXISTS chats (
        id TEXT PRIMARY KEY,
        content TEXT NOT NULL,
        resp_id TEXT,
        role TEXT NOT NULL,
        user_id TEXT NOT NULL,
        context_id TEXT,
        created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
        updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
    )",
    ),
    // After creating row_counter, we backfill the row_counter for existing rows
    // which doesnt have any
    M::up(
        "
        ALTER TABLE CHATS ADD COLUMN row_counter INTEGER;
        UPDATE chats SET row_counter = (
            SELECT rn FROM (
                SELECT id, ROW_NUMBER() OVER ( PARTITION BY user_id ORDER BY id ) as rn FROM chats
            ) t WHERE t.id = chats.id );

        ALTER TABLE CHATS ADD COLUMN session_id TEXT;
        ",
    ),
    M::up(
        "CREATE TABLE IF NOT EXISTS sessions (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            creator_id TEXT NOT NULL,
            created_at INTEGER NOT NULL
        )",
    ),
    M::up("CREATE INDEX idx_chats_session_id ON chats(session_id);"),
    M::up("ALTER TABLE CHATS ADD COLUMN model_name TEXT;"),
    M::up("ALTER TABLE sessions ADD COLUMN snapshot TEXT;"),
];

const CHATS_MIGRATIONS: Migrations = Migrations::from_slice(CHATS_MIGRATION_ARRAY);

pub fn init_db() -> Result<Dbconn> {
    let mut chat_conn = get_db_conn(&DBTYPE::CHAT)?;
    let mut common_conn = get_db_conn(&DBTYPE::COMMON)?;

    apply_migrations(&mut common_conn, &mut chat_conn)?;

    Ok(Dbconn {
        chat: chat_conn,
        common: common_conn,
    })
}

pub fn get_db_conn(db_type: &DBTYPE) -> Result<Connection> {
    let data_dir = DefaultProvider.get_user_data_dir()?;
    let db_path = get_db_path(&data_dir, db_type);
    let passkey = if cfg!(debug_assertions) {
        fetch_dev_passkey(&data_dir)?
    } else {
        fetch_passkey()?
    };
    let conn = Connection::open(db_path)
        .map_err(|e| anyhow!("Failed to create db connection due to {:?}", e))?;

    let cipher_format = format!("x'{}'", passkey);
    conn.pragma_update(None, "KEY", cipher_format)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    info!("DB {:?} Opened", db_type);
    Ok(conn)
}

/// The database [`get_db_conn`] opens, as a handle that can be held across awaits
pub fn get_async_db_conn(db_type: &DBTYPE) -> Result<tokio_rusqlite::Connection> {
    Ok(tokio_rusqlite::Connection::from(get_db_conn(db_type)?))
}

/// What a [`tokio_rusqlite::Connection::call`] closure returned, or that the connection is gone
pub fn call_error(err: tokio_rusqlite::Error<anyhow::Error>) -> anyhow::Error {
    match err {
        tokio_rusqlite::Error::Error(err) => err,
        err => anyhow!("{err}"),
    }
}

fn apply_migrations(common_conn: &mut Connection, chat_conn: &mut Connection) -> Result<()> {
    COMMON_MIGRATIONS
        .to_latest(common_conn)
        .map_err(<rusqlite_migration::Error as Into<anyhow::Error>>::into)?;
    CHATS_MIGRATIONS.to_latest(chat_conn).map_err(|e| e.into())
}
fn get_db_path(data_dir: &Path, db_type: &DBTYPE) -> PathBuf {
    match db_type {
        DBTYPE::COMMON => data_dir.join("common_v2.db"),
        DBTYPE::CHAT => data_dir.join("chats_v2.db"),
    }
}

fn fetch_passkey() -> Result<String> {
    let app_name = get_app_name();
    if let Ok(passkey) = get_passkey(&app_name, "db_passkey") {
        Ok(passkey)
    } else {
        info!("DB passkey not found, creating one..");
        create_and_save_passkey(&app_name, "db_passkey")
    }
}

fn fetch_dev_passkey(data_dir: &Path) -> Result<String> {
    match env::var("TILES_DEV_DB_PASSWORD") {
        Ok(key) => validate_dev_key(key, "TILES_DEV_DB_PASSWORD"),
        Err(env::VarError::NotPresent) => load_or_create_dev_key(data_dir),
        Err(env::VarError::NotUnicode(_)) => {
            bail!("TILES_DEV_DB_PASSWORD must contain exactly 64 hexadecimal characters")
        }
    }
}

fn validate_dev_key(key: String, source: &str) -> Result<String> {
    ensure!(
        key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "{source} must contain exactly 64 hexadecimal characters"
    );
    Ok(key)
}

fn read_dev_key(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(key) => validate_dev_key(
            key.trim_end_matches(['\r', '\n']).to_owned(),
            ".dev_db_passkey",
        )
        .map(Some),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).context("Failed to read .dev_db_passkey"),
    }
}

fn load_or_create_dev_key(data_dir: &Path) -> Result<String> {
    let path = data_dir.join(".dev_db_passkey");
    if let Some(key) = read_dev_key(&path)? {
        return Ok(key);
    }

    for db_type in [DBTYPE::CHAT, DBTYPE::COMMON] {
        match fs::metadata(get_db_path(data_dir, &db_type)) {
            Ok(metadata) if metadata.len() > 0 => {
                // Another process may have saved the key and opened the database.
                return read_dev_key(&path)?.context(
                    "Existing dev database needs its original key. Delete .tiles_dev/ to start fresh, or set TILES_DEV_DB_PASSWORD to the original key",
                );
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err).context("Failed to check the dev database"),
        }
    }

    let key: String = get_random_bytes_32()?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    // Write to an owner-only temporary file before publishing it without replacing a winner.
    let mut file = tempfile::NamedTempFile::new_in(data_dir)?;
    file.write_all(key.as_bytes())?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(&path) {
        Ok(_) => Ok(key),
        Err(err) if err.error.kind() == ErrorKind::AlreadyExists => {
            read_dev_key(&path)?.context("The dev database key disappeared during startup")
        }
        Err(err) => Err(err.error).context("Failed to save .dev_db_passkey"),
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn migrations_test() {
        assert!(COMMON_MIGRATIONS.validate().is_ok());
        assert!(CHATS_MIGRATIONS.validate().is_ok());
    }

    #[test]
    fn license_rollback_recreates_an_empty_table() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        COMMON_MIGRATIONS.to_version(&mut db, 6)?;
        db.execute(
            "INSERT INTO licenses VALUES ('old', 'active', 1, 'id', 1, 1)",
            [],
        )?;
        COMMON_MIGRATIONS.to_latest(&mut db)?;
        assert!(!db.table_exists(None, "licenses_legacy")?);
        assert!(!db.prepare("SELECT 1 FROM licenses")?.exists([])?);

        db.execute_batch(
            "INSERT INTO users (id, user_id, account_type) VALUES ('a', 'b', 'local');
             INSERT INTO licenses VALUES ('issuer', 'did', 'token', 'keys');
             INSERT INTO license_generations VALUES ('issuer', 'did', 1);",
        )?;
        COMMON_MIGRATIONS.to_version(&mut db, 6)?;
        Migrations::from_slice(&COMMON_MIGRATION_ARRAY[..6]).to_latest(&mut db)?;
        assert!(
            db.prepare("SELECT 1 FROM users WHERE id = 'a'")?
                .exists([])?
        );
        assert!(
            !db.prepare("SELECT activation_id FROM licenses")?
                .exists([])?
        );
        COMMON_MIGRATIONS.to_latest(&mut db)?;
        assert!(!db.prepare("SELECT 1 FROM licenses")?.exists([])?);
        assert!(
            !db.prepare("SELECT 1 FROM license_generations")?
                .exists([])?
        );
        Ok(())
    }

    #[test]
    fn concurrent_dev_starts_use_the_same_saved_key() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| load_or_create_dev_key(dir.path()));
            let second = load_or_create_dev_key(dir.path());
            (first.join().unwrap(), second)
        });
        assert_eq!(first?, second?);
        let mode = fs::metadata(dir.path().join(".dev_db_passkey"))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn existing_dev_database_without_key_is_preserved() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = get_db_path(dir.path(), &DBTYPE::COMMON);
        fs::write(&db, b"existing data")?;

        let err = load_or_create_dev_key(dir.path()).unwrap_err();
        assert!(err.to_string().contains("original key"));
        assert!(!dir.path().join(".dev_db_passkey").exists());
        assert_eq!(fs::read(db)?, b"existing data");
        Ok(())
    }
}
