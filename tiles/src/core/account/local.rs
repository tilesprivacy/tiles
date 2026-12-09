//! Local Account
// Stuff related to account and identity system
use anyhow::{Context, Result, anyhow, bail};

use cid::Cid;
use dialog_credentials::{DidKeyResolver, Ed25519Signer, KeyExport};
use dialog_ucan::{
    Delegation, DelegationBuilder, Environment, Invocation, InvocationBuilder,
    UnverifiedRevocations, VerificationContext,
    delegation::policy::predicate::Predicate,
    future::Sendable,
    subject::Subject,
    time::{TimeRange, timestamp::Timestamp},
};

use dialog_varsig::{Did, Principal, Signature, eddsa::Ed25519Signature};
// use dialog
use iroh::SecretKey;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fmt::Display,
    str::FromStr,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_rusqlite::rusqlite::{
    Connection, OptionalExtension, Row, ToSql, params, params_from_iter,
    types::{FromSql, FromSqlError},
};
use toml::Table;
use uuid::Uuid;

use crate::{
    core::{
        account::{create_identity, get_secret_key, get_signing_key},
        storage::db::{DBTYPE, Dbconn, call_error, get_db_conn},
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

/// Token schema
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Token {
    pub id: String,
    pub did: String,
    pub token: String,
    pub cid: String,
    pub r#type: TokenType,
    pub created_at: u64,
    pub updated_at: u64,
    pub aud_did: String,
    pub nickname: Option<String>,
}

impl Token {
    /// Returns a `Token`
    pub fn parse_ucan_delegation(token: &str) -> Result<Self> {
        let delegation_token_bytes = data_encoding::BASE64
            .decode(token.as_bytes())
            .context("Delegation token is in invalid base64")?;
        let delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&delegation_token_bytes)
                .context("Invalid Delegation")?;

        // if delegation command list is empty, that means powerline
        let token_type = if delegation.command().0.is_empty() {
            TokenType::Linked
        } else {
            TokenType::Peer
        };
        Ok(Self {
            id: Uuid::now_v7().to_string(),
            did: delegation.issuer().to_string(),
            token: token.to_string(),
            cid: delegation.to_cid().to_string(),
            r#type: token_type,
            created_at: get_unix_time_now(),
            updated_at: get_unix_time_now(),
            aud_did: delegation.audience().to_string(),
            nickname: None,
        })
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Clone)]
pub enum TokenType {
    // powerline capabilities
    Linked,
    Peer,
}

// TODO: Prolly we got move this token stuff to its own module
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub enum Capability {
    #[serde(rename = "all")]
    All,
    #[serde(rename = "sync")]
    Sync(SyncCaps),
    #[serde(rename = "remote_inference")]
    RemoteInference(RemoteInferenceCaps),
}

impl Capability {
    pub fn commands(&self) -> Vec<String> {
        match self {
            Capability::All => vec![],
            Capability::Sync(sync_cap) => sync_cap.commands(),
            Capability::RemoteInference(remote_caps) => remote_caps.commands(),
        }
    }
}

trait CapabilityType {
    fn get_command(&self) -> String;
    fn commands(&self) -> Vec<String> {
        self.get_command()
            .to_string()
            .split_terminator("/")
            .map(str::to_owned)
            .collect()
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct SyncCaps {
    #[serde(rename = "sessionIds")]
    session_ids: Option<Vec<String>>,
    command: SyncCapsCommand,
}

impl CapabilityType for SyncCaps {
    fn get_command(&self) -> String {
        self.command.to_string()
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub enum SyncCapsCommand {
    #[serde(rename = "all")]
    All,
    #[serde(rename = "push")]
    Push,
    #[serde(rename = "pull")]
    Pull,
}

impl Display for SyncCapsCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncCapsCommand::All => write!(f, "sync"),
            SyncCapsCommand::Push => write!(f, "sync/push"),
            SyncCapsCommand::Pull => write!(f, "sync/pull"),
        }
    }
}
#[derive(Serialize, Deserialize, Debug)]
pub struct RemoteInferenceCaps {
    pub command: RemoteInferenceCapsCommand,
}

impl CapabilityType for RemoteInferenceCaps {
    fn get_command(&self) -> String {
        self.command.to_string()
    }
}

impl Display for RemoteInferenceCapsCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RemoteInferenceCapsCommand::All => write!(f, "remote_inference"),
            RemoteInferenceCapsCommand::Share => write!(f, "remote_inference/share"),
            RemoteInferenceCapsCommand::Use => write!(f, "remote_inference/use"),
        }
    }
}
#[derive(Serialize, Deserialize, Debug)]
pub enum RemoteInferenceCapsCommand {
    #[serde(rename = "all")]
    All,
    #[serde(rename = "share")]
    Share,
    #[serde(rename = "use")]
    Use,
}

impl FromSql for TokenType {
    fn column_result(
        value: tokio_rusqlite::rusqlite::types::ValueRef<'_>,
    ) -> tokio_rusqlite::rusqlite::types::FromSqlResult<Self> {
        match value.as_str()? {
            "linked" => Ok(Self::Linked),
            "peer" => Ok(Self::Peer),
            _token_type => Err(FromSqlError::InvalidType),
        }
    }
}
impl ToSql for TokenType {
    fn to_sql(
        &self,
    ) -> tokio_rusqlite::rusqlite::Result<tokio_rusqlite::rusqlite::types::ToSqlOutput<'_>> {
        match self {
            TokenType::Linked => Ok(tokio_rusqlite::rusqlite::types::ToSqlOutput::Owned(
                tokio_rusqlite::rusqlite::types::Value::Text(String::from("linked")),
            )),
            TokenType::Peer => Ok(tokio_rusqlite::rusqlite::types::ToSqlOutput::Owned(
                tokio_rusqlite::rusqlite::types::Value::Text(String::from("peer")),
            )),
        }
    }
}

impl Display for TokenType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenType::Linked => write!(f, "linked"),
            TokenType::Peer => write!(f, "peer"),
        }
    }
}

impl Display for RootUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "id: {}\nnickname: {}\n", self.id, self.nickname)
    }
}

#[derive(Default)]
pub struct TokenQueryOptions {
    pub issuer_did: Option<String>,
    pub aud_did: Option<String>,
    pub token_type: Option<TokenType>,
}

#[derive(Default)]
pub struct UserQueryOptions {
    pub user_id: Option<String>,
    pub username: Option<String>,
    pub user_ids: Option<Vec<String>>,
}

#[derive(Debug)]
pub struct SameDidDelegation();

impl core::error::Error for SameDidDelegation {}

impl std::fmt::Display for SameDidDelegation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cannot delegate to oneself")
    }
}

fn validate_delegation_target(
    issuer_did: &str,
    audience_did: &str,
) -> std::result::Result<(), SameDidDelegation> {
    if issuer_did == audience_did {
        Err(SameDidDelegation())
    } else {
        Ok(())
    }
}

impl TokenQueryOptions {
    pub fn is_empty(&self) -> bool {
        self.issuer_did.is_none() && self.aud_did.is_none() && self.token_type.is_none()
    }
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
    let root_user = get_root_user_details(&config)?;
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

/// Create a Token which has ucan token string for the given `aud_did` with the given `Capability`
pub async fn create_token(
    aud_did: &str,
    nickname: Option<&str>,
    capability: Capability,
) -> Result<Token> {
    let db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)?;
    let user = get_current_user(&db_conn)?;
    validate_delegation_target(&user.user_id, aud_did)?;
    let app_name = get_app_name();
    let signing_key = get_signing_key(&app_name, &user.user_id)
        .map_err(|e| anyhow!("Failed to process the key from keychain: {}", e))?;
    let keyexport = KeyExport::from(&signing_key.to_bytes());
    let issuer: Ed25519Signer = Ed25519Signer::import(keyexport)
        .await
        .map_err(|_| anyhow!("Failed to convert the key to Ed25519"))?;
    info!("issuer did {}", issuer.ed25519_did());
    // TODO: Getting a db conn again here, cuz the await above could move a
    // db reference to another thread. Use tokio-tokio_rusqlite::rusqlite
    let db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)?;

    let token = generate_delegation_token(issuer, aud_did, nickname, capability, db_conn).await?;
    Ok(token)
}

/// Generates a UCAN delegation token and saves it in the DB
async fn generate_delegation_token(
    issuer: Ed25519Signer,
    aud_did: &str,
    nickname: Option<&str>,
    capabilities: Capability,
    db_conn: Connection,
) -> Result<Token> {
    let aud_did = Did::from_str(aud_did)?;
    let subject = Subject::Specific(Did::from_str(&issuer.ed25519_did().to_string())?);
    let (commands, predicates, token_type) = generate_commands_and_predicates(capabilities);
    let delegation = DelegationBuilder::<Ed25519Signature>::new()
        .issuer(issuer)
        .audience(&aud_did)
        .subject(subject)
        .policy(predicates)
        //TODO: generating token with an expiry of an year, assuming this is for powerline user, will make it configurable when we do on-demand remote_inference
        .expiration(Timestamp::new(
            SystemTime::now() + Duration::from_secs(86400 * 365),
        )?)
        .command(commands)
        .try_build()
        .await
        .map_err(|e| anyhow!("Generating delegation token failed due to {}", e))?;

    // if we are creating a Linked Token then don't set a nickname, since we anyway get the reverse delegation token from the peer, so nickname can be derived then. This also prevents overwriting peer nickname with ours during reverse delegation during the link process
    let nickname = if matches!(token_type, TokenType::Linked) {
        None
    } else {
        nickname
    };
    let delegation_token = save_token(&db_conn, delegation, nickname, token_type)?;
    Ok(delegation_token)
}

/// Infer rules needed for token generation from the passed capability
fn generate_commands_and_predicates(
    capability: Capability,
) -> (Vec<String>, Vec<Predicate>, TokenType) {
    let mut commands = vec![];
    let predicates: Vec<Predicate> = vec![];
    let token_type = match capability {
        Capability::All => TokenType::Linked,
        Capability::Sync(SyncCaps {
            session_ids: _,
            command,
        }) => {
            commands.push(command.to_string());
            TokenType::Peer
        }
        Capability::RemoteInference(RemoteInferenceCaps { command }) => {
            commands.push(command.to_string());
            TokenType::Peer
        }
    };

    (commands, predicates, token_type)
}

pub fn add_token(
    delegation_token: &str,
    db_conn: &Connection,
    nickname: Option<&str>,
) -> Result<Token> {
    let delegation_token_bytes = data_encoding::BASE64
        .decode(delegation_token.as_bytes())
        .context("Delegation token is in invalid base64")?;
    let delegation: Delegation<Ed25519Signature> =
        serde_ipld_dagcbor::from_slice(&delegation_token_bytes).context("Invalid Delegation")?;

    // if delegation command list is empty, that means powerline
    let token_type = if delegation.command().0.is_empty() {
        TokenType::Linked
    } else {
        TokenType::Peer
    };
    let token = save_token(db_conn, delegation, nickname, token_type)?;
    Ok(token)
}

/// Fetch all the tokens that are delegated by the given `issuer_did` by the type of token as optional
pub fn fetch_delegated_tokens(
    issuer_did: &str,
    conn: &Connection,
    token_type: Option<TokenType>,
) -> Result<Vec<Token>> {
    let tokens = fetch_tokens(
        conn,
        TokenQueryOptions {
            issuer_did: Some(issuer_did.to_string()),
            token_type,
            ..Default::default()
        },
    )?;
    Ok(tokens)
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

/// Revokes the peer by deleting the related delegations and the peer itself
pub fn revoke_peer(peer_did: &str, user: &User, conn: &Connection) -> Result<()> {
    let txn = conn.unchecked_transaction()?;
    let tokens = fetch_linked_tokens(&txn, &user.user_id)?;

    let link_token = tokens.iter().find(|t| t.aud_did == peer_did);

    if let Some(token) = link_token {
        if let Err(err) = delete_token_by_cid(&txn, &token.cid) {
            return Err(anyhow!(
                "Failed to delete the delegation token from peer due to {:?}",
                err
            ));
        }
    } else {
        return Err(anyhow!("Delegation token from the peer not found"));
    }

    // also try to delete the link token this peer delegated to us
    let tokens = fetch_linked_tokens(&txn, peer_did)?;
    let link_token = tokens.iter().find(|t| t.aud_did == user.user_id);
    // We don't error out if below fails. Since its a cleanup process and returning error leaks abstraction of reverse delegation while linking
    // See core::network::mod.rs::initiate_device_linking()
    if let Some(token) = link_token {
        if let Err(err) = delete_token_by_cid(&txn, &token.cid) {
            log::error!(
                "Failed to delete the delegation token from peer due to {:?}",
                err
            )
        };
    } else {
        log::error!("Delegation token from the peer not found")
    };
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

fn delete_user(conn: &Connection, did: &str) -> Result<()> {
    let mut stmt = conn.prepare("DELETE FROM users WHERE user_id= ?1 and account_type = 'peer'")?;
    match stmt.execute([did]) {
        Ok(0) => Err(anyhow!("User not found")),
        Ok(_) => Ok(()),
        Err(err) => Err(anyhow!(err.to_string())),
    }
}
pub fn fetch_tokens(conn: &Connection, filter: TokenQueryOptions) -> Result<Vec<Token>> {
    let mut final_query: String = String::from("");
    let base_query =
        "SELECT id, did, token, cid, created_at, updated_at, type, aud_did, nickname FROM tokens";

    final_query.push_str(base_query);

    let mut clauses: Vec<&str> = vec![];
    let mut params: Vec<String> = vec![];
    if let Some(issuer_did) = filter.issuer_did {
        clauses.push("did = ?");
        params.push(issuer_did);
    }

    if let Some(aud_did) = filter.aud_did {
        clauses.push("aud_did = ?");
        params.push(aud_did);
    }

    if let Some(token_type) = filter.token_type {
        clauses.push("type = ?");
        params.push(token_type.to_string());
    }

    if !clauses.is_empty() {
        final_query.push_str(" WHERE ");
        final_query.push_str(&clauses.join(" AND "));
    }

    final_query.push_str(" ORDER BY updated_at");

    let mut stmt = conn.prepare(&final_query)?;
    let token_rows = stmt.query_map(params_from_iter(params.iter()), |row| {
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
    })?;

    let mut tokens: Vec<Token> = vec![];

    for token in token_rows {
        tokens.push(token?);
    }
    Ok(tokens)
}

/// Fetch the tokens with given issuer_did and that are linked
pub fn fetch_linked_tokens(conn: &Connection, issuer_did: &str) -> Result<Vec<Token>> {
    fetch_tokens(
        conn,
        TokenQueryOptions {
            issuer_did: Some(issuer_did.to_string()),
            token_type: Some(TokenType::Linked),
            ..Default::default()
        },
    )
}

/// Saves the token and also tries to create the peer mentioned in the
/// delegation
fn save_token<S: Signature>(
    conn: &Connection,
    delegation: Delegation<S>,
    nickname: Option<&str>,
    token_type: TokenType,
) -> Result<Token> {
    let issuer_did = delegation.issuer().did();
    let aud_did = delegation.audience().did();
    let token_cid = delegation
        .to_cid()
        .to_string_of_base(cid::multibase::Base::Base64)?;
    let token_serialized = serde_ipld_dagcbor::to_vec(&delegation)?;

    let token = data_encoding::BASE64.encode(&token_serialized);

    let user = get_current_user(conn)?;

    // Who is the peer here in the delegation, we or another user
    let peer_user = if aud_did.as_str() != user.user_id {
        aud_did.as_str()
    } else {
        issuer_did.as_str()
    };

    let txn = conn.unchecked_transaction()?;

    let resp = {
        let mut stmt = txn.prepare(
        "insert into tokens(id, did, token, cid, created_at, updated_at, type, aud_did, nickname) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) on conflict(did, aud_did) where type = 'linked' do update set token = ?3, updated_at = ?6, cid = ?4, nickname = ?9",
    )?;

        let resp = match stmt.execute(params![
            Uuid::now_v7().to_string(),
            issuer_did.as_str().to_owned(),
            token,
            token_cid,
            get_unix_time_now() as f64,
            get_unix_time_now() as f64,
            token_type,
            aud_did.as_str(),
            nickname
        ]) {
            Ok(_res) => {
                let token = fetch_token_by_cid(&token_cid, conn)?;
                Ok(token.expect("Expected token"))
            }
            Err(err) => Err(anyhow!("Err inserting token due to {}", err)),
        }?;

        // We kinda do the unique username check in the query itself, so that we can assign username as None if conflict happens. This is fine as a local user can change this peer's username to whatever they wants later. Usernames are always local and not globally unique unlike DIDs
        let mut stmt2= txn.prepare("INSERT INTO users (id, user_id, username, active_profile, account_type, root, created_at, updated_at) SELECT ?1, ?2, CASE WHEN ?3 IS NOT NULL AND EXISTS (SELECT 1 FROM users WHERE username = ?3 AND user_id IS NOT ?2) THEN NULL ELSE ?3 END, ?4, ?5, ?6, ?7, ?8 ON CONFLICT(user_id) DO UPDATE SET username = excluded.username, updated_at = excluded.updated_at WHERE excluded.username IS NOT NULL")?;

        match stmt2.execute(params![
            Uuid::now_v7().to_string(),
            peer_user.to_string(),
            nickname,
            false,
            ACCOUNT::PEER.to_string(),
            false,
            get_unix_time_now() as f64,
            get_unix_time_now() as f64,
        ]) {
            Ok(_res) => {
                log::info!("New peer updated");
                Ok(resp)
            }

            Err(err) => Err(anyhow!("Err insertin new peer due to {}", err)),
        }?
    };
    txn.commit()?;
    Ok(resp)
}

/// Create an invocation token with the delegation tokens
pub async fn create_invocation_token(
    tokens_delegated: Vec<&str>,
    conn: tokio_rusqlite::Connection,
    capability: Capability,
) -> Result<String> {
    let user = conn
        .call(|conn| get_current_user(conn))
        .await
        .map_err(call_error)?;
    let app_name = get_app_name();
    let signing_key = get_signing_key(&app_name, &user.user_id)?;
    let keyexport = KeyExport::from(&signing_key.to_bytes());
    let issuer: Ed25519Signer = Ed25519Signer::import(keyexport).await?;
    generate_invocation_token(issuer, tokens_delegated, capability).await
}

// TODO: Later add more validations as in  expiry, signature or are theses
// done while parsingto a Delegation struct
pub fn is_valid_delegation(token: &str) -> Result<()> {
    if let Ok(token_bytes) = data_encoding::BASE64.decode(token.as_bytes())
        && let Ok(_delegation) =
            serde_ipld_dagcbor::from_slice::<Delegation<Ed25519Signature>>(&token_bytes)
    {
        Ok(())
    } else {
        Err(anyhow!("Invalid UCAN token"))
    }
}

async fn generate_invocation_token(
    issuer: Ed25519Signer,
    tokens_delegated: Vec<&str>,
    capability: Capability,
) -> Result<String> {
    if tokens_delegated.is_empty() {
        return Err(anyhow!("Atleast one delegated token was expected"));
    };

    let (commands, _predicates, _token_type) = generate_commands_and_predicates(capability);
    let mut delegations: Vec<Delegation<Ed25519Signature>> = vec![];
    for token in tokens_delegated {
        let token_delegated_in_bytes = data_encoding::BASE64.decode(token.as_bytes())?;
        delegations.push(serde_ipld_dagcbor::from_slice(&token_delegated_in_bytes)?)
    }

    let invocation = InvocationBuilder::<Ed25519Signature>::new()
        .issuer(issuer)
        .audience(delegations[0].issuer())
        .subject(delegations[0].issuer())
        .command(commands)
        .proofs(delegations.iter().map(|d| d.to_cid()).collect())
        .try_build()
        .await?;

    let invocation_serialized = serde_ipld_dagcbor::to_vec(&invocation)
        .context("Failed to serialize invocation to dag cbor bytes")?;

    let invocation_token = data_encoding::BASE64.encode(&invocation_serialized);

    Ok(invocation_token)
}

pub async fn verify_invocation(invocation: Invocation<Ed25519Signature>) -> Result<()> {
    let db_conn: Connection = get_db_conn(&DBTYPE::COMMON)?;

    verify_invocation_with_conn(invocation, db_conn).await
}

pub(crate) async fn verify_invocation_with_conn(
    invocation: Invocation<Ed25519Signature>,
    db_conn: Connection,
) -> Result<()> {
    process_invocation_verification(invocation, db_conn).await
}

pub fn parse_invocation_token(invocation_token: &str) -> Result<Invocation<Ed25519Signature>> {
    let invocation_token_bytes = data_encoding::BASE64.decode(invocation_token.as_bytes())?;

    let invocation: Invocation<Ed25519Signature> =
        serde_ipld_dagcbor::from_slice(&invocation_token_bytes)?;

    Ok(invocation)
}

async fn process_invocation_verification(
    invocation: Invocation<Ed25519Signature>,
    db_conn: Connection,
) -> Result<()> {
    let hash_store: HashMap<Cid, Arc<Delegation<Ed25519Signature>>> = HashMap::new();

    let delegation_store: Arc<Mutex<HashMap<Cid, Arc<Delegation<Ed25519Signature>>>>> =
        Arc::new(Mutex::new(hash_store));

    let tokens = fetch_delegated_tokens(invocation.audience().as_ref(), &db_conn, None)?;

    {
        let mut delegation_store_guard = delegation_store.lock().unwrap();

        for token in tokens {
            let delegation_token_bytes = data_encoding::BASE64.decode(token.token.as_bytes())?;
            let delegation: Delegation<Ed25519Signature> =
                serde_ipld_dagcbor::from_slice(&delegation_token_bytes)?;

            delegation_store_guard.insert(Cid::from_str(&token.cid)?, Arc::new(delegation));
        }
    }

    let env = Environment::new(
        delegation_store.clone(),
        DidKeyResolver,
        UnverifiedRevocations,
    );

    let ctx = VerificationContext::at(&env, Some(Timestamp::now()));

    match invocation.check::<Sendable, _, _, _>(&ctx).await {
        Ok(_res) => Ok(()),
        Err(err) => {
            warn!("Invocation verification failed due to {:?}", err);
            Err(anyhow!("Invocation verification failed due to {:?}", err))
        }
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

pub async fn create_auth_invocation_token(
    subject_did: &str,
    common_conn: tokio_rusqlite::Connection,
    capability: Capability,
) -> Result<String> {
    let sub_did = subject_did.to_owned();
    let user_did = common_conn
        .call(|conn| get_current_user(conn))
        .await
        .map_err(call_error)?;
    let delegated_tokens = common_conn
        .call(move |conn| fetch_delegated_tokens(&sub_did, conn, None))
        .await
        .map_err(call_error)?;

    // we need to find the delegated token, that can cover the capability
    // we needed for the invocation and not expired

    let valid_delegated_tokens = delegated_tokens
        .iter()
        .filter(|token| {
            let res = data_encoding::BASE64
                .decode(token.token.as_bytes())
                .map_err(|err| anyhow!("decode err {:?}", err))
                .and_then(|delegation_token_bytes| {
                    serde_ipld_dagcbor::from_slice::<Delegation<Ed25519Signature>>(
                        &delegation_token_bytes,
                    )
                    .map_err(|err| anyhow!("decode err {:?}", err))
                    .map(|delegation| {
                        is_valid_delegation_for_invocation_command(
                            &delegation,
                            &capability,
                            &user_did.user_id,
                        )
                    })
                });
            res.unwrap_or_default()
        })
        .collect::<Vec<&Token>>();

    if valid_delegated_tokens.is_empty() {
        bail!("No delegations available for this invocation");
    } else {
        create_invocation_token(
            vec![valid_delegated_tokens[0].token.as_str()],
            common_conn,
            capability,
        )
        .await
    }
}

fn is_valid_delegation_for_invocation_command(
    delegation: &Delegation<Ed25519Signature>,
    invocation_capability: &Capability,
    user_did: &str,
) -> bool {
    let del_cmds = delegation.command().segments();

    let inv_cmds = invocation_capability.commands();

    let is_time_valid = TimeRange::from(delegation).check(&Timestamp::now()).is_ok();
    delegation.audience().as_str() == user_did && inv_cmds.starts_with(del_cmds) && is_time_valid
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::core::account::local::{
        RootUser, create_root_account, get_current_user, get_root_user_details, set_nickname,
    };
    use crate::core::storage::db::DbconnAsync;
    use anyhow::Result;
    use serde_json::json;
    use tokio_rusqlite::rusqlite::Connection;
    use toml::Table;

    fn use_sample_keyring_store() -> Result<()> {
        keyring_core::set_default_store(keyring_core::sample::Store::new()?);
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

    #[test]
    fn create_token_rejects_the_current_user_as_audience() {
        let user_id = "did:key:z6MkpCurrentUser";

        let error = validate_delegation_target(user_id, user_id)
            .expect_err("a user must not delegate a token to itself");

        assert_eq!(error.to_string(), "Cannot delegate to oneself");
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

    #[test]
    fn test_valid_add_token() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ=";

        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, None);
        let resp = add_token(token, &db_conn.common, None);

        assert!(resp.is_ok());
        let token_struct = resp.unwrap();
        assert_eq!(token_struct.token, token);
        assert_eq!(token_struct.r#type, TokenType::Linked);

        let peer = get_user_info(&db_conn.common, &token_struct.aud_did).unwrap();
        assert_eq!(peer.username, None);
        assert!(matches!(peer.account_type, ACCOUNT::PEER));
    }

    #[test]
    fn test_valid_add_token_but_with_same_name() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ=";

        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(
            &db_conn.common,
            Some("did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5".to_string()),
        );
        let resp = add_token(token, &db_conn.common, Some("bunty"));

        assert!(resp.is_ok());
        let token_struct = resp.unwrap();
        assert_eq!(token_struct.token, token);
        assert_eq!(token_struct.r#type, TokenType::Linked);

        let peer = get_user_info(&db_conn.common, &token_struct.aud_did).unwrap();
        assert_eq!(peer.username, Some("bunty".to_string()));
        assert!(matches!(peer.account_type, ACCOUNT::PEER));

        let token = "glhARHCdirxNbF0FacMvSW5Se+eNV5yPkVtq9EliSNX879iYM4bZEQwQsDzl5HFFtX8A+ETBX17dz2u3Ihjdqi6rD6JhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4OGRpZDprZXk6ejZNa3FQbnZwMnhFUWFiRlo4bzF2eEFzOUJGVDJkTXVZM0cyaThXdjNKRHNOUDFNY2NtZGEvY2V4cBpszCIRY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUIkXrgZSswKCMsMtZGovTkQ=";
        let resp = add_token(token, &db_conn.common, Some("bunty"));
        let peers = fetch_users(
            &db_conn.common,
            UserQueryOptions {
                user_ids: Some(vec![
                    "did:plc:mbk6wgmxiatotzy5b3q57naw".to_string(),
                    "did:key:z6MkqPnvp2xEQabFZ8o1vxAs9BFT2dMuY3G2i8Wv3JDsNP1M".to_string(),
                ]),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            peers
                .iter()
                .any(|p| p.username == Some("bunty".to_string()))
        );
        assert!(peers.iter().any(|p| p.username.is_none()));

        assert!(resp.is_ok())
    }
    #[test]
    fn test_add_token_with_none_nickname_does_not_upsert_existing_user() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ=";
        let peer_did = "did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5";

        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, None);
        save_peer_account_db(&db_conn.common, peer_did, "existing-nickname").unwrap();

        add_token(token, &db_conn.common, None).unwrap();

        let peer = get_user_info(&db_conn.common, peer_did).unwrap();
        assert_eq!(peer.username.as_deref(), Some("existing-nickname"));
    }

    #[test]
    fn test_revoke_token_deletes_linked_token() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ=";
        let token_bytes = data_encoding::BASE64.decode(token.as_bytes()).unwrap();
        let delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&token_bytes).unwrap();
        let issuer_did = delegation.issuer().did().to_string();

        let db_conn = setup_db_conn_v2();
        let user = create_dummy_user(&db_conn.common, Some(issuer_did.clone()));
        let added_token = add_token(token, &db_conn.common, None).unwrap();

        assert_eq!(
            fetch_linked_tokens(&db_conn.common, &issuer_did)
                .unwrap()
                .len(),
            1
        );

        assert!(
            get_user(&db_conn.common, &added_token.aud_did)
                .unwrap()
                .is_some()
        );
        revoke_peer(&added_token.aud_did, &user, &db_conn.common).unwrap();

        assert!(
            get_user(&db_conn.common, &added_token.aud_did)
                .unwrap()
                .is_none()
        );

        assert!(
            fetch_linked_tokens(&db_conn.common, &issuer_did)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_revoke_token_returns_error_when_linked_token_is_missing() {
        let db_conn = setup_db_conn_v2();
        let user = create_dummy_user(&db_conn.common, Some("did:plc:missing-issuer".to_owned()));

        let result = revoke_peer("did:key:missing-peer", &user, &db_conn.common);

        assert!(result.is_err());
    }

    #[test]
    fn test_fetching_linked_tokens() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ=";

        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, None);
        let resp = add_token(token, &db_conn.common, None);

        assert!(resp.is_ok());

        let users = fetch_users(
            &db_conn.common,
            UserQueryOptions {
                ..Default::default()
            },
        )
        .unwrap();

        println!("{:?}", users);
        let token_struct = resp.unwrap();
        assert_eq!(token_struct.token, token);
        assert_eq!(token_struct.r#type, TokenType::Linked);
        let linked_tokens = fetch_linked_tokens(
            &db_conn.common,
            "did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5",
        )
        .unwrap();

        assert_eq!(linked_tokens.len(), 1)
    }

    #[test]
    fn test_valid_add_token_multiple_same_did_aud_did() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ=";

        let did = "did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5";
        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, None);
        let resp = add_token(token, &db_conn.common, None);
        assert!(resp.is_ok());

        assert_eq!(resp.unwrap().token, token);

        let tokenb = "glhACMCMJFAYFQBP/AwhUuH6A1B5eQWo1EWBg5X8B5CXAyDAb/LhTSM6ndct/N/0rz2K2tdOLkUFAkowwR4sd02zCKJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SJYY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUFSdn3+p0ErihX4qr3oZZFo=";

        let _resp = add_token(tokenb, &db_conn.common, None);

        let added_tokens =
            fetch_delegated_tokens(did, &db_conn.common, Some(TokenType::Linked)).unwrap();

        assert_eq!(added_tokens[0].token, tokenb);
    }

    #[test]
    fn test_valid_add_token_multiple_same_did_aud_did_not_linked_device() {
        let token = "glhADK2Ve9OyeCax365HyOtRP7y0H1qqfnZJjF8K2lcmCG5ludHKvWV7veoTTM0cuaqtkA+nNWrSVcexHrBobVCIBaJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZHEvcmVtb3RlX2luZmVyZW5jZWNleHAabKS2P2Npc3N4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1Y3BvbIBjc3VieDhkaWQ6a2V5Ono2TWtxa1BZVTNlVVNzN1BnNE5zU1ROYm05aEtaNE1VOTk3d0tGYkJ3dDlnRDVrNWVub25jZVCrDOFqEFvQ8bt4XBtHe9Bn";

        let did = "did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5";
        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, None);
        let resp = add_token(token, &db_conn.common, None);
        assert!(resp.is_ok());

        let token_struct = resp.unwrap();
        assert_eq!(token_struct.r#type, TokenType::Peer);
        assert_eq!(token_struct.token, token);

        let tokenb = "glhAUlzEEyhWb4rmH/P0tjNv0cdxjSpZ2c4KiNhgOyRp06Kfps9pmUowDtLXUi+cpqO78AO8zQGHeMZIxDU++oBADaJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZHEvcmVtb3RlX2luZmVyZW5jZWNleHAabKS2dGNpc3N4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1Y3BvbIBjc3VieDhkaWQ6a2V5Ono2TWtxa1BZVTNlVVNzN1BnNE5zU1ROYm05aEtaNE1VOTk3d0tGYkJ3dDlnRDVrNWVub25jZVDLlcBTLJtaix333xmQXf5E";

        let _resp = add_token(tokenb, &db_conn.common, None);
        let added_tokens =
            fetch_delegated_tokens(did, &db_conn.common, Some(TokenType::Peer)).unwrap();
        assert_eq!(added_tokens[1].token, tokenb);
    }
    #[test]
    fn test_invalid_token_in_add_token() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ";

        let db_conn = setup_db_conn_v2();

        let resp = add_token(token, &db_conn.common, None);

        assert!(resp.is_err());
    }

    #[tokio::test]
    async fn test_generate_token() {
        let signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, None);
        let token = generate_delegation_token(
            signer,
            "did:key:z6Mkp1F7iJfUaj8Yp9nBNEvL3pCz42QBHtzaV4JQw3xjn5ww",
            None,
            Capability::All,
            db_conn.common,
        )
        .await;

        assert!(token.is_ok());
        let token = token.unwrap();
        assert_eq!(token.nickname, None);
        assert_eq!(token.r#type, TokenType::Linked);
        let t_token = token.token.clone();
        let delegation_token_bytes = data_encoding::BASE64.decode(t_token.as_bytes()).unwrap();
        let delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&delegation_token_bytes)
                .context("Invalid DID")
                .unwrap();

        let commands: Vec<String> = vec![];
        assert_eq!(commands, delegation.command().0);

        assert_eq!(
            delegation.audience().to_string(),
            "did:key:z6Mkp1F7iJfUaj8Yp9nBNEvL3pCz42QBHtzaV4JQw3xjn5ww"
        );
    }

    #[tokio::test]
    async fn test_generate_token_with_invalid_aud_did() {
        let signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let db_conn = setup_db_conn_v2();
        let token =
            generate_delegation_token(signer, "did:ka", None, Capability::All, db_conn.common)
                .await;
        assert!(token.is_err())
    }

    #[tokio::test]
    async fn test_generate_token_persists_metadata_and_peer_command() {
        let signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let issuer_did = signer.ed25519_did().to_string();
        let audience_did = "did:key:z6Mkp1F7iJfUaj8Yp9nBNEvL3pCz42QBHtzaV4JQw3xjn5ww";
        let db = setup_db_conn_v2();

        let _user = create_dummy_user(&db.common, None);
        let token = generate_delegation_token(
            signer,
            audience_did,
            Some("alice"),
            Capability::Sync(SyncCaps {
                session_ids: None,
                command: SyncCapsCommand::Push,
            }),
            db.common,
        )
        .await
        .unwrap();

        assert_eq!(token.did, issuer_did);
        assert_eq!(token.aud_did, audience_did);
        assert_eq!(token.nickname.as_deref(), Some("alice"));
        assert!(matches!(token.r#type, TokenType::Peer));
        assert!(!token.cid.is_empty());

        let t_token = token.token.clone();
        let delegation_token_bytes = data_encoding::BASE64.decode(t_token.as_bytes()).unwrap();
        let delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&delegation_token_bytes)
                .context("Invalid DID")
                .unwrap();

        let commands: Vec<&str> = vec!["sync", "push"];
        assert_eq!(commands, delegation.command().0);
    }

    #[tokio::test]
    async fn test_invocation_verification() {
        let db_conn = setup_db_conn_v2();
        let issued_signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let audience_signer = Ed25519Signer::import(&[100; 32]).await.unwrap();
        let _user = create_dummy_user(&db_conn.common, None);
        let token_delegated = generate_delegation_token(
            issued_signer,
            &audience_signer.ed25519_did().to_string(),
            None,
            Capability::All,
            db_conn.common,
        )
        .await
        .unwrap();

        let token_delegated_in_bytes = data_encoding::BASE64
            .decode(token_delegated.token.clone().as_bytes())
            .unwrap();
        let _delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&token_delegated_in_bytes).unwrap();

        let invocation_token = generate_invocation_token(
            audience_signer,
            vec![&token_delegated.token],
            Capability::All,
        )
        .await
        .unwrap();

        let invocation_token_bytes = data_encoding::BASE64
            .decode(invocation_token.as_bytes())
            .unwrap();
        let _inv: Invocation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&invocation_token_bytes).unwrap();

        let db_conn = setup_db_conn_v2();
        let token_delegated_in_bytes = data_encoding::BASE64
            .decode(token_delegated.token.clone().as_bytes())
            .unwrap();
        let delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&token_delegated_in_bytes).unwrap();
        let _user = create_dummy_user(&db_conn.common, None);
        let _ = save_token(&db_conn.common, delegation, None, TokenType::Linked);
        let inv = parse_invocation_token(&invocation_token).unwrap();
        assert!(
            process_invocation_verification(inv, db_conn.common)
                .await
                .is_ok()
        );
    }

    #[test]
    fn test_caps_structs() {
        let caps = json!({"type": "sync", "command": "all"});

        let _cap_s: Capability = serde_json::from_value(caps).unwrap();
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
    //TODO: Rework this test, once we add tokio-rusqlite
    #[tokio::test]
    async fn test_revoke_tokens() {
        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(
            &db_conn.common,
            Some("did:key:z6Mkp1F7iJfUaj8Yp9nBNEvL3pCz42QBHtzaV4JQw3xjn5wl".to_string()),
        );
        let signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let _token = generate_delegation_token(
            signer,
            "did:key:z6Mkp1F7iJfUaj8Yp9nBNEvL3pCz42QBHtzaV4JQw3xjn5ww",
            None,
            Capability::All,
            db_conn.common,
        )
        .await
        .unwrap();

        // let resp = add_token(&token.token, &db_conn.common, None);

        // assert!(resp.is_ok());
        // let token_struct = resp.unwrap();
        // assert_eq!(token_struct.token, token.token);
        // assert_eq!(token_struct.r#type, TokenType::Linked);
        // let linked_tokens =
        //     fetch_linked_tokens(&db_conn.common, "did:plc:mbk6wgmxiatotzy5b3q57naw").unwrap();

        // assert_eq!(linked_tokens.len(), 1)
    }

    #[tokio::test]
    async fn test_invocation_verification_w_escalated_command() {
        let db_conn = setup_db_conn_v2();
        let issued_signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let audience_signer = Ed25519Signer::import(&[100; 32]).await.unwrap();

        let _user = create_dummy_user(&db_conn.common, None);
        let token_delegated = generate_delegation_token(
            issued_signer,
            &audience_signer.ed25519_did().to_string(),
            None,
            Capability::Sync(SyncCaps {
                session_ids: None,
                command: SyncCapsCommand::All,
            }),
            db_conn.common,
        )
        .await
        .unwrap();

        println!("del\n{}", token_delegated.token.clone());
        let token_delegated_in_bytes = data_encoding::BASE64
            .decode(token_delegated.token.clone().as_bytes())
            .unwrap();
        let _delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&token_delegated_in_bytes).unwrap();

        let invocation_token = generate_invocation_token(
            audience_signer,
            vec![&token_delegated.token],
            Capability::All,
        )
        .await
        .unwrap();

        println!("{:?}", invocation_token);
        let invocation_token_bytes = data_encoding::BASE64
            .decode(invocation_token.as_bytes())
            .unwrap();
        let _inv: Invocation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&invocation_token_bytes).unwrap();

        let db_conn = setup_db_conn_v2();
        let token_delegated_in_bytes = data_encoding::BASE64
            .decode(token_delegated.token.clone().as_bytes())
            .unwrap();
        let delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&token_delegated_in_bytes).unwrap();
        let _user = create_dummy_user(&db_conn.common, None);
        let _ = save_token(&db_conn.common, delegation, None, TokenType::Linked);
        let inv = parse_invocation_token(&invocation_token).unwrap();

        assert!(
            process_invocation_verification(inv, db_conn.common)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_valid_delegation_for_inv() {
        let db_conn = setup_db_conn_v2();
        let issued_signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let audience_signer = Ed25519Signer::import(&[100; 32]).await.unwrap();

        let _user = create_dummy_user(&db_conn.common, None);
        let token_delegated = generate_delegation_token(
            issued_signer,
            &audience_signer.ed25519_did().to_string(),
            None,
            Capability::Sync(SyncCaps {
                session_ids: None,
                command: SyncCapsCommand::Pull,
            }),
            db_conn.common,
        )
        .await
        .unwrap();

        let token_delegated_in_bytes = data_encoding::BASE64
            .decode(token_delegated.token.clone().as_bytes())
            .unwrap();
        let delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&token_delegated_in_bytes).unwrap();

        assert!(!is_valid_delegation_for_invocation_command(
            &delegation,
            &Capability::Sync(SyncCaps {
                session_ids: None,
                command: SyncCapsCommand::All
            }),
            &audience_signer.ed25519_did().to_string()
        ));

        assert!(is_valid_delegation_for_invocation_command(
            &delegation,
            &Capability::Sync(SyncCaps {
                session_ids: None,
                command: SyncCapsCommand::Pull
            }),
            &audience_signer.ed25519_did().to_string()
        ));

        assert!(!is_valid_delegation_for_invocation_command(
            &delegation,
            &Capability::All,
            &audience_signer.ed25519_did().to_string()
        ))
    }
}
