//! Local Account
// Stuff related to account and identity system
use anyhow::{Result, anyhow};

// use dialog
use iroh::SecretKey;
use serde::{Deserialize, Serialize};
use std::{
    fmt::Display,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_rusqlite::rusqlite::{
    Connection, OptionalExtension, Row, ToSql, params_from_iter, types::FromSqlError,
};
use toml::Table;
use uuid::Uuid;

use crate::{
    core::{
        account::{authz::token::Token, create_identity, get_secret_key},
        storage::db::Dbconn,
    },
    daemon::authz::UpdatePeerParams,
    utils::{
        config::{
            ConfigProvider, DefaultProvider, get_app_name, get_or_create_config,
            save_config_with_provider,
        },
        get_unix_time_now,
    },
};
const ROOT_USER_CONFIG_KEY: &str = "root-user";

const ROOT_PARSE_ERROR: &str = "Failed to parse root user config";

#[derive(Serialize, Debug)]
pub struct RootUser {
    pub id: String,
    pub nickname: String,
}

// Type of User account
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ACCOUNT {
    // root account, created in the system
    LOCAL,

    // remote account
    PEER,
}

#[derive(Debug)]
pub struct AccountError {
    pub error: String,
}

impl Display for AccountError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}
impl std::error::Error for AccountError {}
impl TryFrom<String> for ACCOUNT {
    type Error = AccountError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        let value_lower = value.to_lowercase();
        match value_lower.as_str() {
            "local" => Ok(ACCOUNT::LOCAL),
            "peer" => Ok(ACCOUNT::PEER),
            _ => Err(AccountError {
                error: "Invalid account type".to_owned(),
            }),
        }
    }
}
impl Display for ACCOUNT {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LOCAL => write!(f, "{}", String::from("local")),
            Self::PEER => write!(f, "{}", String::from("peer")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    // unique uuidv7
    pub id: String,
    // did:key
    pub user_id: String,
    // nickname of the user
    pub username: Option<String>,
    // is this identity, user is using everywhere in Tiles
    pub active_profile: bool,
    // LOCAL / PEER(other identities other than user's)
    pub account_type: ACCOUNT,
    // The first identity created locally
    pub root: bool,
    pub created_at: u64,
    pub updated_at: u64,
}

impl Display for RootUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "id: {}\nnickname: {}\n", self.id, self.nickname)
    }
}

#[derive(Default)]
pub struct UserQueryOptions {
    pub user_id: Option<String>,
    pub username: Option<String>,
    pub user_ids: Option<Vec<String>>,
}

impl RootUser {
    pub fn new(config: &Table) -> Result<Self> {
        let id = config
            .get("id")
            .ok_or_else(|| anyhow!("Missing ID"))?
            .as_str()
            .ok_or_else(|| anyhow!("ID not a string"))?;
        let nickname = config
            .get("nickname")
            .ok_or_else(|| anyhow!("Missing Nickname"))?
            .as_str()
            .ok_or_else(|| anyhow!("Nickname not a string"))?;
        Ok(RootUser {
            id: id.to_owned(),
            nickname: nickname.to_owned(),
        })
    }

    pub fn to_table(&self) -> Table {
        let mut root_user_table = Table::new();
        root_user_table.insert(String::from("id"), toml::Value::String(self.id.clone()));
        root_user_table.insert(
            String::from("nickname"),
            toml::Value::String(self.nickname.clone()),
        );
        root_user_table
    }
}

/// Returns a `RootUser`, which represents a root user
///
/// # Params
///
/// - config: A `Table` type of entire config.toml file
pub fn get_root_user_details(config: &Table) -> Result<RootUser> {
    let root_user = config
        .get(ROOT_USER_CONFIG_KEY)
        .ok_or_else(|| anyhow!(ROOT_PARSE_ERROR))?;
    let root_user_table = root_user
        .as_table()
        .ok_or_else(|| anyhow!("root user not a table"))?;
    RootUser::new(root_user_table)
}

/// Create a root account
/// Stores the private credentials in OS secure password manager
///
/// # Params
///
/// - config: A `Table` type of entire config.toml file
/// - nickname: Nickname for the identity (Optional)
///
/// Returns the root_user_config as a `Table` type
pub async fn create_root_account(config: &Table, nickname: Option<String>) -> Result<Table> {
    let root_user = config
        .get(ROOT_USER_CONFIG_KEY)
        .ok_or_else(|| anyhow!("{} doesn't exist", ROOT_USER_CONFIG_KEY))?;
    let root_user_table = root_user
        .as_table()
        .ok_or_else(|| anyhow!(ROOT_PARSE_ERROR))?;
    let root_user_data = RootUser::new(root_user_table)?;
    let did = root_user_data.id;
    if did.is_empty() {
        Ok(create_root_user(root_user_table, nickname).await?)
    } else {
        Ok(root_user_table.clone())
    }
}

/// Save the root config in `Table` type to config.toml
///
/// # Params
///
/// - config: A `Table` type of entire config.toml file
/// - root_user_config: A `Table` type of root user
pub fn save_root_account(config: Table, root_user_config: &Table) -> Result<()> {
    save_root_account_with_provider(config, root_user_config, DefaultProvider)
}

pub fn save_root_account_with_provider(
    mut config: Table,
    root_user_config: &Table,
    provider: impl ConfigProvider,
) -> Result<()> {
    config.insert(
        String::from(ROOT_USER_CONFIG_KEY),
        toml::Value::Table(root_user_config.clone()),
    );
    save_config_with_provider(&config, provider)
}

/// Sets nickname for the root account
///
/// # Params
///
/// - config: A `Table` type of entire config.toml file
/// - nickname: Nickname for the identity
///
/// Returns the root_user_config as a `Table` type
pub fn set_nickname(config: &Table, nickname: &str) -> Result<Table> {
    let root_user = config
        .get(ROOT_USER_CONFIG_KEY)
        .ok_or_else(|| anyhow!("{} doesn't exist", ROOT_USER_CONFIG_KEY))?;

    let mut root_user_table = root_user
        .as_table()
        .ok_or_else(|| anyhow!(ROOT_PARSE_ERROR))?
        .clone();
    let did = root_user_table
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or(anyhow!("Failed to get id from config"))?;
    if did.is_empty() {
        Err(anyhow::anyhow!("No Root user available"))
    } else {
        root_user_table.insert("id".to_owned(), toml::Value::String(did.to_owned()));
        root_user_table.insert(
            "nickname".to_owned(),
            toml::Value::String(nickname.to_owned()),
        );
        Ok(root_user_table)
    }
}

/// Get current active local user details
pub fn get_current_user(conn: &Connection) -> Result<User> {
    let mut fetch_current_user = conn.prepare("select id, user_id, username, account_type, active_profile, root, created_at, updated_at  from users where active_profile= true")?;

    fetch_current_user
        .query_one([], |row| {
            let account_type: String = row.get(3)?;
            let created_at: f64 = row.get(6)?;
            let updated_at: f64 = row.get(7)?;
            Ok(User {
                id: row.get(0)?,
                user_id: row.get(1)?,
                username: row.get(2)?,
                account_type: ACCOUNT::try_from(account_type).map_err(FromSqlError::other)?,
                active_profile: row.get(4)?,
                root: row.get(5)?,

                created_at: created_at as u64,
                updated_at: updated_at as u64,
            })
        })
        .map_err(<tokio_rusqlite::rusqlite::Error as Into<anyhow::Error>>::into)
}

pub fn get_user(conn: &Connection, did: &str) -> Result<Option<User>> {
    let mut fetch_current_user = conn.prepare("select id, user_id, username, account_type, active_profile, root, created_at, updated_at  from users where user_id= ?1")?;

    fetch_current_user
        .query_one([did], |row| {
            let account_type: String = row.get(3)?;
            let created_at: f64 = row.get(6)?;
            let updated_at: f64 = row.get(7)?;
            Ok(User {
                id: row.get(0)?,
                user_id: row.get(1)?,
                username: row.get(2)?,
                account_type: ACCOUNT::try_from(account_type).map_err(FromSqlError::other)?,
                active_profile: row.get(4)?,
                root: row.get(5)?,

                created_at: created_at as u64,
                updated_at: updated_at as u64,
            })
        })
        .optional()
        .map_err(<tokio_rusqlite::rusqlite::Error as Into<anyhow::Error>>::into)
}

pub fn save_root_account_db(db_conn: &Dbconn) -> Result<()> {
    let config = get_or_create_config(DefaultProvider)?;
    save_configured_root_account(db_conn, &config)
}

fn save_configured_root_account(db_conn: &Dbconn, config: &Table) -> Result<()> {
    if !config.contains_key(ROOT_USER_CONFIG_KEY) {
        return Ok(());
    }
    let root_user = get_root_user_details(config)?;
    if root_user.id.is_empty() {
        return Ok(());
    }

    let user = User {
        id: Uuid::now_v7().to_string(),
        user_id: root_user.id,
        username: Some(root_user.nickname),
        account_type: ACCOUNT::LOCAL,
        active_profile: true,
        root: true,
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_secs(),
        updated_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_secs(),
    };

    let mut fetch_root_user = db_conn
        .common
        .prepare("select id from users where root = true")?;

    match fetch_root_user.query_one([], |_row| Ok(())) {
        Err(tokio_rusqlite::rusqlite::Error::QueryReturnedNoRows) => {
            db_conn.common.execute("insert into users (id, user_id, username, active_profile, account_type, root) values
                (?1, ?2, ?3,?4, ?5, ?6)", (&user.id.to_string(), &user.user_id, &user.username, &user.active_profile,
                    user.account_type.to_string(),  &user.root))?;
            Ok(())
        }
        Err(_err) => Err(anyhow!("Fetching user from db failed")),
        _ => Ok(()),
    }
}

pub fn save_peer_account_db(db_conn: &Connection, user_id: &str, nickname: &str) -> Result<()> {
    let user = User {
        id: Uuid::now_v7().to_string(),
        user_id: String::from(user_id),
        username: Some(String::from(nickname)),
        account_type: ACCOUNT::PEER,
        active_profile: false,
        root: false,
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_secs(),
        updated_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_secs(),
    };
    db_conn.execute(
        "insert into users (id, user_id, username, active_profile, account_type, root) values
                (?1, ?2, ?3,?4, ?5, ?6)",
        (
            &user.id.to_string(),
            &user.user_id,
            &user.username,
            &user.active_profile,
            user.account_type.to_string(),
            &user.root,
        ),
    )?;
    Ok(())
}

pub fn fetch_token_by_cid(cid: &str, conn: &Connection) -> Result<Option<Token>> {
    let fetch_resp = conn.query_row(
        "SELECT id, did, token, cid, created_at, updated_at, type, aud_did, nickname FROM tokens WHERE cid= ?1",
        [cid],
        |row| {
            Ok(Token {
                id: row.get(0)?,
                did: row.get(1)?,
                token: row.get(2)?,
                cid: row.get(3)?,
                created_at: row.get::<usize, f64>(4)? as u64,
                updated_at: row.get::<usize, f64>(5)? as u64,
                r#type: row.get(6)?,
                aud_did: row.get(7)?,
                nickname: row.get(8)?,
            })
        },
    );
    match fetch_resp {
        Ok(token) => Ok(Some(token)),
        Err(tokio_rusqlite::rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(err) => Err(Into::into(err)),
    }
}

/// Revokes the peer by deleting all the tokens related to it
pub fn revoke_peer(peer_did: &str, conn: &Connection) -> Result<()> {
    let txn = conn.unchecked_transaction()?;

    if let Err(err) = delete_tokens_by_peer(&txn, peer_did) {
        return Err(anyhow!(
            "Failed to delete the tokens from peer due to {:?}",
            err
        ));
    }

    delete_user(&txn, peer_did)?;
    txn.commit()?;
    Ok(())
}

pub fn delete_token_by_cid(conn: &Connection, cid: &str) -> Result<()> {
    let mut stmt = conn.prepare("DELETE FROM tokens WHERE cid= ?1")?;
    match stmt.execute([cid]) {
        Ok(0) => Err(anyhow!("Token was not deleted")),
        Ok(_) => Ok(()),
        Err(err) => Err(anyhow!(err.to_string())),
    }
}

pub fn delete_tokens_by_peer(conn: &Connection, peer_id: &str) -> Result<()> {
    let mut stmt = conn.prepare("DELETE FROM tokens WHERE aud_did= ?1 or did = ?1")?;
    match stmt.execute([peer_id]) {
        Ok(_) => Ok(()),
        Err(err) => Err(anyhow!(err.to_string())),
    }
}

fn delete_user(conn: &Connection, did: &str) -> Result<()> {
    let mut stmt = conn.prepare("DELETE FROM users WHERE user_id= ?1 and account_type = 'peer'")?;
    match stmt.execute([did]) {
        Ok(0) => Err(anyhow!("User not found")),
        Ok(_) => Ok(()),
        Err(err) => Err(anyhow!(err.to_string())),
    }
}

async fn create_root_user(root_user_config: &Table, nickname: Option<String>) -> Result<Table> {
    let mut root_user_table = root_user_config.clone();
    let app_name = get_app_name();
    match create_identity(&app_name).await {
        Ok(did) => {
            root_user_table.insert("id".to_owned(), toml::Value::String(did));
            if let Some(nickname) = nickname {
                root_user_table.insert("nickname".to_owned(), toml::Value::String(nickname));
            }
            Ok(root_user_table)
        }
        Err(err) => Err(err),
    }
}

fn parse_user_from_row(row: &Row<'_>) -> Result<User, tokio_rusqlite::rusqlite::Error> {
    let account_type: String = row.get(4)?;
    let created_at: f64 = row.get(6)?;
    let updated_at: f64 = row.get(7)?;
    Ok(User {
        id: row.get(0)?,
        user_id: row.get(1)?,
        username: row.get(2)?,
        account_type: ACCOUNT::try_from(account_type).map_err(FromSqlError::other)?,
        active_profile: row.get(3)?,
        root: row.get(5)?,

        created_at: created_at as u64,
        updated_at: updated_at as u64,
    })
}
/// Gets a user account by its DID
pub fn get_user_info(conn: &Connection, did: &str) -> Result<User> {
    let mut fetch_user = conn.prepare("select id, user_id, username, active_profile,account_type, root, created_at, updated_at from users    where user_id = ?1")?;

    match fetch_user.query_one([did], parse_user_from_row) {
        Ok(user) => Ok(user),
        Err(tokio_rusqlite::rusqlite::Error::QueryReturnedNoRows) => {
            Err(anyhow!("Peer doesnt exist"))
        }
        Err(err) => {
            log::error!("{:?}", err);
            Err(anyhow!("Fetching user from db failed due to {:?}", err))
        }
    }
}

pub fn get_peer_list(db_conn: &Connection) -> Result<Vec<User>> {
    let mut stmt= db_conn.prepare("select id, user_id, username,active_profile, account_type, root, created_at, updated_at  from users where account_type != \'local\'")?;

    let user_rows = stmt
        .query_map([], parse_user_from_row)
        .map_err(<tokio_rusqlite::rusqlite::Error as Into<anyhow::Error>>::into)?;

    let mut peer_list: Vec<User> = vec![];

    for peer in user_rows {
        peer_list.push(peer?);
    }

    Ok(peer_list)
}

//TODO: Revoke the peers connected to online too
pub fn unlink(db_conn: &Connection, user_id: &str) -> Result<()> {
    let user = get_current_user(db_conn)?;
    if user.user_id == user_id {
        return Err(anyhow!("Cannot unlink yourself"));
    }

    match db_conn.execute(
        "delete from users where user_id = ?1 and account_type != \'local\'",
        [user_id],
    ) {
        Ok(0) => Err(anyhow!("A peer with DID {} doesn't exist", user_id)),
        Ok(_) => Ok(()),
        Err(err) => Err(anyhow!("Unable to unlink the peer due to {:?}", err)),
    }
}

pub fn get_app_secret_key(did: &str) -> Result<SecretKey> {
    let app_name = get_app_name();
    get_secret_key(&app_name, did)
}

pub fn create_dummy_user(conn: &Connection, did: Option<String>) -> User {
    let user_id = if let Some(did_str) = did {
        did_str
    } else {
        let uuid_did = Uuid::now_v7().to_string();
        format!("did:key:{}", uuid_did.split('-').collect::<Vec<&str>>()[0])
    };
    let chunk = "nickname";
    let id = Uuid::now_v7().to_string();
    let username = format!("nickname-{}", chunk);
    let user = User {
        id,
        user_id,
        username: Some(username),
        account_type: ACCOUNT::LOCAL,
        active_profile: true,
        root: true,
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_secs(),
        updated_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_secs(),
    };
    conn.execute(
        "insert into users (id, user_id, username, active_profile, account_type, root) values
                (?1, ?2, ?3,?4, ?5, ?6)",
        (
            &user.id.to_string(),
            &user.user_id,
            &user.username,
            &user.active_profile,
            user.account_type.to_string(),
            &user.root,
        ),
    )
    .unwrap();
    user
}

/// Updates a user
pub fn update_user(conn: &Connection, update_params: UpdatePeerParams) -> Result<User> {
    let mut final_query: String = String::from("");
    let base_query = "UPDATE users";

    final_query.push_str(base_query);

    let mut updates: Vec<&str> = vec![];
    let mut params: Vec<Box<dyn ToSql>> = vec![];

    if let Some(username) = update_params.username {
        updates.push("username = ?");
        params.push(Box::new(username));
    }

    if !updates.is_empty() {
        final_query.push_str(" SET ");
        updates.push("updated_at = ?");
        params.push(Box::new(get_unix_time_now() as f64));
        final_query.push_str(&updates.join(" , "));
    } else {
        return Err(anyhow!("No params given to update"));
    }

    final_query.push_str(" WHERE user_id = ?");
    params.push(Box::new(update_params.user_did.clone()));

    let mut stmt = conn.prepare(&final_query)?;

    match stmt.execute(params_from_iter(params)) {
        Ok(_res) => get_user(conn, &update_params.user_did).and_then(|res| {
            if let Some(result) = res {
                Ok(result)
            } else {
                Err(anyhow!("User not found"))
            }
        }),
        Err(err)
            if err
                .to_string()
                .contains("UNIQUE constraint failed: users.username") =>
        {
            Err(anyhow!("Nickname already exists!".to_string()))
        }
        Err(err) => Err(anyhow!("Error updating user due to {}", err)),
    }
}

pub fn fetch_users(conn: &Connection, filter: UserQueryOptions) -> Result<Vec<User>> {
    let mut final_query: String = String::from("");
    let base_query = "SELECT id, user_id, username, active_profile, account_type, root, created_at, updated_at FROM users";

    final_query.push_str(base_query);

    let mut clauses: Vec<String> = vec![];
    let mut params: Vec<String> = vec![];
    if let Some(issuer_did) = filter.user_id {
        clauses.push("user_id= ?".to_string());
        params.push(issuer_did);
    }

    if let Some(username) = filter.username {
        clauses.push("username = ?".to_string());
        params.push(username);
    }

    if let Some(user_ids) = filter.user_ids
        && !user_ids.is_empty()
    {
        let placeholder = std::iter::repeat_n("?", user_ids.len())
            .collect::<Vec<&str>>()
            .join(",");
        let placeholder_str = format!("user_id in ({})", placeholder);
        clauses.push(placeholder_str);
        params = [params.clone(), user_ids].concat();
    }

    if !clauses.is_empty() {
        final_query.push_str(" WHERE ");
        final_query.push_str(&clauses.join(" AND "));
    }

    final_query.push_str(" ORDER BY updated_at");

    let mut stmt = conn.prepare(&final_query)?;
    let user_rows = stmt.query_map(params_from_iter(params.iter()), parse_user_from_row)?;

    let mut users: Vec<User> = vec![];

    for user in user_rows {
        users.push(user?);
    }
    Ok(users)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::core::account::local::{
        RootUser, create_root_account, get_current_user, get_root_user_details, set_nickname,
    };
    use crate::core::storage::db::DbconnAsync;
    use anyhow::Result;
    use tokio_rusqlite::rusqlite::Connection;
    use toml::Table;

    fn use_sample_keyring_store() -> Result<()> {
        keyring_core::set_default_store(keyring_core::sample::Store::new()?);
        Ok(())
    }

    #[test]
    fn root_account_is_saved_only_after_configuration() -> Result<()> {
        let db = setup_db_conn_v2();
        save_configured_root_account(&db, &Table::new())?;
        let empty = toml::from_str("[root-user]\nid = ''\nnickname = ''")?;
        save_configured_root_account(&db, &empty)?;
        let count: i64 = db
            .common
            .query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))?;
        assert_eq!(count, 0);

        let configured = toml::from_str("[root-user]\nid = 'did:key:xyz'\nnickname = 'Desk'")?;
        save_configured_root_account(&db, &configured)?;
        let user = get_current_user(&db.common)?;
        assert!(user.root);
        assert_eq!(user.user_id, "did:key:xyz");
        Ok(())
    }

    #[test]
    fn malformed_root_account_still_fails_initialization() -> Result<()> {
        let db = setup_db_conn_v2();
        let config = toml::from_str("[root-user]\nid = 42\nnickname = ''")?;
        assert!(save_configured_root_account(&db, &config).is_err());
        Ok(())
    }

    #[test]
    fn test_get_root_user_details_empty_id() -> Result<()> {
        let config: Table = toml::from_str(
            r#"
                [root-user]
                id = ''
                nickname = ''
            "#,
        )
        .unwrap();
        let acc_details = get_root_user_details(&config)?;
        assert!(acc_details.id.is_empty());
        Ok(())
    }

    #[test]
    fn test_get_root_user_details_valid_id() -> Result<()> {
        let config: Table = toml::from_str(
            r#"
                [root-user]
                id = 'did:key:xyz'
                nickname = ''
            "#,
        )
        .unwrap();
        let acc_details = get_root_user_details(&config)?;
        assert!(acc_details.id.contains("did:key"));
        Ok(())
    }

    #[tokio::test]
    async fn test_create_root_account_but_exists() {
        let config: Table = toml::from_str(
            r#"
                [root-user]
                id = 'did:key:xyz'
                nickname = ''
            "#,
        )
        .unwrap();
        let root_user = create_root_account(&config, None).await.unwrap();

        assert_eq!(
            root_user.get("id").unwrap().as_str().unwrap(),
            "did:key:xyz"
        );
    }

    #[tokio::test]
    async fn test_create_root_account_new() -> Result<()> {
        use_sample_keyring_store()?;
        let config: Table = toml::from_str(
            r#"
                [root-user]
                id = ''
                nickname = ''
            "#,
        )
        .unwrap();
        let root_user = create_root_account(&config, None).await.unwrap();

        assert_ne!(
            root_user.get("id").unwrap().as_str().unwrap(),
            "did:key:xyz"
        );

        assert!(
            root_user
                .get("id")
                .unwrap()
                .as_str()
                .unwrap()
                .starts_with("did:key")
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_create_root_account_new_w_nickname() -> Result<()> {
        use_sample_keyring_store()?;
        let config: Table = toml::from_str(
            r#"
                [root-user]
                id = ''
                nickname = ''
            "#,
        )
        .unwrap();
        let root_user = create_root_account(&config, Some(String::from("madclaws")))
            .await
            .unwrap();

        assert_ne!(
            root_user.get("id").unwrap().as_str().unwrap(),
            "did:key:xyz"
        );

        assert!(
            root_user
                .get("id")
                .unwrap()
                .as_str()
                .unwrap()
                .starts_with("did:key")
        );

        assert_eq!(
            root_user.get("nickname").unwrap().as_str().unwrap(),
            "madclaws"
        );
        Ok(())
    }

    #[test]
    fn test_get_root_user_details_missing_key() {
        let config: Table = toml::from_str(
            r#"
                # no root-user table
                [other]
                foo = "bar"
            "#,
        )
        .unwrap();

        let res = get_root_user_details(&config);
        assert!(res.is_err(), "Expected error when root-user key is missing");
    }

    #[test]
    fn test_root_user_new_wrong_types() {
        // id is integer, nickname is table
        let config: Table = toml::from_str(
            r#"
                [root-user]
                id = 123
                nickname = { nested = "value" }
            "#,
        )
        .unwrap();

        let root_tbl = config.get("root-user").unwrap().as_table().unwrap().clone();
        assert!(
            RootUser::new(&root_tbl).is_err(),
            "Expected error for wrong types"
        );
    }

    #[test]
    fn test_root_user_roundtrip_table() -> Result<()> {
        let user = RootUser {
            id: "did:key:abc".into(),
            nickname: "nick".into(),
        };
        let tbl = user.to_table();
        let parsed = RootUser::new(&tbl)?;
        assert_eq!(parsed.id, user.id);
        assert_eq!(parsed.nickname, user.nickname);
        Ok(())
    }

    #[test]
    fn test_set_nickname_but_invalid_config() {
        let config: Table = toml::from_str(
            r#"
                [ruser]
                id = ''
            "#,
        )
        .unwrap();

        assert!(set_nickname(&config, "madclaws").is_err())
    }

    #[test]
    fn test_set_nickname_success() {
        let config: Table = toml::from_str(
            r#"
                [root-user]
                id = 'did:key:xyz'
                nickname = ''
            "#,
        )
        .unwrap();

        let updated = set_nickname(&config, "madclaws").expect("nickname update should succeed");
        assert_eq!(
            updated.get("id").and_then(|v| v.as_str()),
            Some("did:key:xyz")
        );
        assert_eq!(
            updated.get("nickname").and_then(|v| v.as_str()),
            Some("madclaws")
        );
    }

    #[test]
    fn test_set_nickname_with_empty_id_fails() {
        let config: Table = toml::from_str(
            r#"
                [root-user]
                id = ''
                nickname = ''
            "#,
        )
        .unwrap();

        let err = set_nickname(&config, "madclaws").expect_err("empty id should fail");
        assert!(err.to_string().contains("No Root user available"));
    }

    pub fn setup_db_schema() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "
    CREATE TABLE IF NOT EXISTS users (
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
            ",
            [],
        )
        .unwrap();

        conn.execute(
            "CREATE TABLE IF NOT EXISTS tokens (
            id TEXT PRIMARY KEY,
            did TEXT NOT NULL,
            cid TEXT NOT NULL,
            token TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            type TEXT NOT NULL,
            aud_did TEXT,
            nickname TEXT
        );",
            [],
        )
        .unwrap();

        conn.execute(
            "CREATE UNIQUE INDEX did_aud_type ON tokens(did, aud_did) WHERE type = 'linked';",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE UNIQUE INDEX user_id_unique_idx ON users(user_id);",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE UNIQUE INDEX user_name_unique_idx ON users(username);",
            [],
        )
        .unwrap();
        conn
    }

    #[test]
    fn revoke_peer_deletes_tokens_in_both_directions_only() -> Result<()> {
        let conn = setup_db_schema();
        let peer = "did:key:peer";
        save_peer_account_db(&conn, peer, "peer")?;
        for (id, did, audience) in [
            ("outbound", "did:key:local", peer),
            ("inbound", peer, "did:key:local"),
            ("unrelated", "did:key:local", "did:key:other"),
        ] {
            conn.execute(
                "INSERT INTO tokens (id, did, cid, token, created_at, updated_at, type, aud_did)
                 VALUES (?1, ?2, ?1, ?1, 0, 0, 'linked', ?3)",
                (id, did, audience),
            )?;
        }

        revoke_peer(peer, &conn)?;

        assert!(get_user(&conn, peer)?.is_none());
        assert!(fetch_token_by_cid("outbound", &conn)?.is_none());
        assert!(fetch_token_by_cid("inbound", &conn)?.is_none());
        assert!(fetch_token_by_cid("unrelated", &conn)?.is_some());
        Ok(())
    }

    #[test]
    fn revoke_peer_rolls_back_token_deletion_if_peer_is_missing() -> Result<()> {
        let conn = setup_db_schema();
        let peer = "did:key:missing-peer";
        conn.execute(
            "INSERT INTO tokens (id, did, cid, token, created_at, updated_at, type, aud_did)
             VALUES ('outbound', 'did:key:local', 'outbound', 'outbound', 0, 0, 'linked', ?1)",
            [peer],
        )?;

        assert!(revoke_peer(peer, &conn).is_err());
        assert!(fetch_token_by_cid("outbound", &conn)?.is_some());
        Ok(())
    }

    #[test]
    fn test_get_user_when_no_user() {
        let conn = setup_db_schema();
        assert!(get_current_user(&conn).is_err())
    }

    #[test]
    fn test_get_current_user_valid() {
        let conn = setup_db_schema();
        let user = User {
            id: Uuid::now_v7().to_string(),
            user_id: String::from("did"),
            username: Some(String::from("nickname")),
            account_type: ACCOUNT::LOCAL,
            active_profile: true,
            root: true,
            created_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time went backwards")
                .as_secs(),
            updated_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time went backwards")
                .as_secs(),
        };

        let mut fetch_root_user = conn
            .prepare("select id from users where root = true")
            .unwrap();

        match fetch_root_user.query_one([], |_row| Ok(())) {
            Err(tokio_rusqlite::rusqlite::Error::QueryReturnedNoRows) => {
                conn.execute("insert into users (id, user_id, username, active_profile, account_type, root) values
                (?1, ?2, ?3,?4, ?5, ?6)", (&user.id.to_string(), &user.user_id, &user.username, &user.active_profile,
                    user.account_type.to_string(),  &user.root)).unwrap();
            }
            Err(_err) => (),
            _ => (),
        }

        assert!(get_current_user(&conn).is_ok())
    }

    #[test]
    fn test_get_current_user_invalid_account_type_fails() {
        let conn = setup_db_schema();
        conn.execute(
            "insert into users (id, user_id, username, active_profile, account_type, root, created_at, updated_at)
            values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            (
                Uuid::now_v7().to_string(),
                "did:key:test",
                "nickname",
                true,
                "unknown",
                true,
                1_i64,
                1_i64,
            ),
        )
        .unwrap();

        assert!(get_current_user(&conn).is_err());
    }

    #[test]
    fn test_get_current_user_inactive_only_rows_fails() {
        let conn = setup_db_schema();
        conn.execute(
            "insert into users (id, user_id, username, active_profile, account_type, root, created_at, updated_at)
            values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            (
                Uuid::now_v7().to_string(),
                "did:key:test",
                "nickname",
                false,
                "local",
                true,
                1_i64,
                1_i64,
            ),
        )
        .unwrap();

        assert!(get_current_user(&conn).is_err());
    }

    fn create_user(conn: &Connection, account_type: ACCOUNT) -> User {
        let user = User {
            id: Uuid::now_v7().to_string(),
            user_id: String::from("did"),
            username: Some(String::from("nickname")),
            account_type,
            active_profile: true,
            root: true,
            created_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time went backwards")
                .as_secs(),
            updated_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time went backwards")
                .as_secs(),
        };

        conn.execute("insert into users (id, user_id, username, active_profile, account_type, root) values (?1, ?2, ?3,?4, ?5, ?6)", (&user.id.to_string(), &user.user_id, &user.username, &user.active_profile,
        user.account_type.to_string(),  &user.root)).unwrap();
        user
    }

    #[test]
    fn test_list_peers_with_atleast_0_peer() {
        let conn = setup_db_schema();
        let _local_user = create_user(&conn, ACCOUNT::LOCAL);

        let user_list = get_peer_list(&conn).unwrap();

        assert!(user_list.is_empty())
    }

    #[test]
    fn test_list_peers_with_more_than_0_peer() {
        let conn = setup_db_schema();
        let _local_user = create_user(&conn, ACCOUNT::LOCAL);
        save_peer_account_db(&conn, "did:jey:varathan", "varathan").unwrap();
        let user_list = get_peer_list(&conn).unwrap();

        assert!(!user_list.is_empty())
    }

    #[test]
    fn test_unlink_valid_peer() {
        let conn = setup_db_schema();
        let _local_user = create_user(&conn, ACCOUNT::LOCAL);
        save_peer_account_db(&conn, "did:jey:varathan", "varathan").unwrap();
        let user_list = get_peer_list(&conn).unwrap();

        assert!(!user_list.is_empty());

        unlink(&conn, "did:jey:varathan").unwrap();
        let user_list = get_peer_list(&conn).unwrap();
        assert!(user_list.is_empty());
    }

    #[test]
    fn test_try_unlink_local() {
        let conn = setup_db_schema();
        let local_user = create_user(&conn, ACCOUNT::LOCAL);

        assert!(unlink(&conn, &local_user.user_id).is_err())
    }

    #[test]
    fn test_get_user_info() {
        let conn = setup_db_schema();
        let _local_user = create_user(&conn, ACCOUNT::LOCAL);
        save_peer_account_db(&conn, "did:jey:varathan", "varathan").unwrap();
        let user_info = get_user_info(&conn, "did:jey:varathan");
        assert!(user_info.is_ok())
    }

    #[test]
    fn test_fetch_users_without_filter() {
        let conn = setup_db_schema();
        let local_user = create_user(&conn, ACCOUNT::LOCAL);
        save_peer_account_db(&conn, "did:jey:varathan", "varathan").unwrap();
        save_peer_account_db(&conn, "did:jey:another", "another").unwrap();

        let users = fetch_users(&conn, UserQueryOptions::default()).unwrap();

        assert_eq!(users.len(), 3);
        assert!(users.iter().any(|user| user.user_id == local_user.user_id));
        assert!(users.iter().any(|user| user.user_id == "did:jey:varathan"));
        assert!(users.iter().any(|user| user.user_id == "did:jey:another"));
    }

    #[test]
    fn test_fetch_users_by_user_id() {
        let conn = setup_db_schema();
        save_peer_account_db(&conn, "did:jey:varathan", "varathan").unwrap();
        save_peer_account_db(&conn, "did:jey:another", "another").unwrap();

        let users = fetch_users(
            &conn,
            UserQueryOptions {
                user_id: Some("did:jey:varathan".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(users.len(), 1);
        assert_eq!(users[0].user_id, "did:jey:varathan");
        assert_eq!(users[0].username.as_deref(), Some("varathan"));
    }

    #[test]
    fn test_fetch_users_by_user_ids() {
        let conn = setup_db_schema();
        save_peer_account_db(&conn, "did:jey:varathan", "varathan").unwrap();
        save_peer_account_db(&conn, "did:jey:another", "another").unwrap();
        save_peer_account_db(&conn, "did:jey:third", "third").unwrap();

        let users = fetch_users(
            &conn,
            UserQueryOptions {
                user_ids: Some(vec![
                    "did:jey:varathan".to_owned(),
                    "did:jey:third".to_owned(),
                ]),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(users.len(), 2);
        assert!(users.iter().any(|user| user.user_id == "did:jey:varathan"));
        assert!(users.iter().any(|user| user.user_id == "did:jey:third"));
        assert!(!users.iter().any(|user| user.user_id == "did:jey:another"));
    }

    #[test]
    fn test_fetch_users_by_username() {
        let conn = setup_db_schema();
        save_peer_account_db(&conn, "did:jey:varathan", "varathan").unwrap();
        save_peer_account_db(&conn, "did:jey:another", "another").unwrap();

        let users = fetch_users(
            &conn,
            UserQueryOptions {
                username: Some("varathan".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(users.len(), 1);
        assert_eq!(users[0].user_id, "did:jey:varathan");
        assert_eq!(users[0].username.as_deref(), Some("varathan"));
    }

    #[test]
    fn test_update_user_updates_only_requested_user() {
        let conn = setup_db_schema();
        save_peer_account_db(&conn, "did:jey:varathan", "varathan").unwrap();
        save_peer_account_db(&conn, "did:jey:another", "another").unwrap();

        let updated_user = update_user(
            &conn,
            UpdatePeerParams {
                user_did: "did:jey:varathan".to_owned(),
                username: Some("updated-varathan".to_owned()),
            },
        )
        .unwrap();

        assert_eq!(updated_user.user_id, "did:jey:varathan");
        assert_eq!(updated_user.username.as_deref(), Some("updated-varathan"));
        assert_eq!(
            get_user_info(&conn, "did:jey:another")
                .unwrap()
                .username
                .as_deref(),
            Some("another")
        );
    }

    #[test]
    fn test_update_user_returns_error_for_missing_user() {
        let conn = setup_db_schema();
        save_peer_account_db(&conn, "did:jey:varathan", "varathan").unwrap();

        let result = update_user(
            &conn,
            UpdatePeerParams {
                user_did: "did:jey:missing".to_owned(),
                username: Some("new-name".to_owned()),
            },
        );

        assert!(result.is_err());
        assert_eq!(
            get_user_info(&conn, "did:jey:varathan")
                .unwrap()
                .username
                .as_deref(),
            Some("varathan")
        );
    }

    pub fn setup_db_conn_v2() -> Dbconn {
        Dbconn {
            chat: crate::core::chats::tests::setup_db_schema(),
            common: setup_db_schema(),
        }
    }

    pub fn setup_db_conn_v2_async() -> DbconnAsync {
        DbconnAsync {
            chat: tokio_rusqlite::Connection::from(crate::core::chats::tests::setup_db_schema()),
            common: tokio_rusqlite::Connection::from(setup_db_schema()),
        }
    }
}
