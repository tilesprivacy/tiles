//! Module that deals with authorization primitives

use std::{
    fmt::Display,
    str::FromStr,
    time::{Duration, SystemTime},
};

use crate::{
    core::{
        account::{
            authz::{
                TokenCreateRequest,
                capability::{Capability, generate_commands_and_predicates},
            },
            get_signing_key,
            local::{ACCOUNT, fetch_token_by_cid, get_current_user},
        },
        storage::db::call_error,
    },
    utils::{config::get_app_name, get_unix_time_now},
};
use anyhow::{Context, Result, anyhow, bail};

use dialog_credentials::{DidKeyResolver, Ed25519Signer, KeyExport};
use dialog_ucan::{
    Container, Delegation, DelegationBuilder, DelegationChain, Environment, Invocation,
    InvocationBuilder, InvocationChain, UnverifiedRevocations, VerificationContext,
    delegation::policy::predicate::Predicate,
    subject::Subject,
    time::{TimeRange, timestamp::Timestamp},
};
use dialog_varsig::{AnySignature, Did, Principal, Signature, eddsa::Ed25519Signature};
use futures_util::TryFutureExt;
use log::{info, warn};

use serde::{Deserialize, Serialize};
use tokio_rusqlite::rusqlite::{
    Connection, ToSql, params, params_from_iter,
    types::{FromSql, FromSqlError},
};
use uuid::Uuid;
#[derive(Debug)]
pub struct SameDidDelegation();

// for powerline users (linked devices) the token expiration in 1 year
pub const POWERLINE_EXPIRATION_SECS: u64 = 86400 * 365;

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
    // converts the bytes to base64 string for REST APIS
    #[serde(default, with = "base64_option")]
    pub delegation_chain: Option<Vec<u8>>,
}

/// One delegation in a decoded chain, ordered from root to leaf.
#[derive(Debug, Serialize)]
pub struct InspectedDelegation {
    pub cid: String,
    pub issuer: String,
    pub audience: String,
    pub subject: Option<String>,
    pub command: String,
    pub policy: Vec<Predicate>,
    pub not_before: Option<u64>,
    pub expiration: Option<u64>,
    pub metadata: serde_json::Value,
    pub nonce: String,
}

impl Token {
    /// Returns a `Token`
    pub fn parse_ucan_delegation(token: &str) -> Result<Self> {
        let delegation_chain = Self::get_delegation_chain_from_str(token)?;

        // if delegation command list is empty, that means powerline
        let token_type = if delegation_chain.ability() == "/" {
            TokenType::Linked
        } else {
            TokenType::Peer
        };
        let leaf_delegation = get_last_delegation(&delegation_chain)?;

        let token_serialized = serde_ipld_dagcbor::to_vec(&leaf_delegation)?;

        let token = data_encoding::BASE64.encode(&token_serialized);
        Ok(Self {
            id: Uuid::now_v7().to_string(),
            did: leaf_delegation.issuer().to_string(),
            token: token.to_string(),
            cid: leaf_delegation.to_cid().to_string(),
            r#type: token_type,
            created_at: get_unix_time_now(),
            updated_at: get_unix_time_now(),
            aud_did: leaf_delegation.audience().to_string(),
            nickname: None,
            delegation_chain: Some(delegation_chain.to_bytes()?),
        })
    }

    pub fn get_delegation_chain(&self) -> Result<DelegationChain> {
        if let Some(chain) = &self.delegation_chain {
            DelegationChain::try_from(chain.as_slice()).map_err(Into::into)
        } else {
            bail!("Delegation chain not found")
        }
    }

    pub fn encode_delegation_chain(&self) -> Result<String> {
        let chain = self.get_delegation_chain()?;
        let encoded = Container::from(&chain).encode(dialog_ucan::Tag::Base64)?;
        String::from_utf8(encoded).map_err(Into::into)
    }

    pub fn get_delegation_chain_from_str(delegation_token: &str) -> Result<DelegationChain> {
        // because the serialize delegationChain is containerized tagged base64
        let delegation_chain_container = Container::decode(delegation_token.as_bytes())?;

        DelegationChain::try_from(delegation_chain_container).map_err(Into::into)
    }

    /// Inspect every delegation in a chain token, from root to leaf.
    pub fn inspect_delegation_chain(delegation_token: &str) -> Result<Vec<InspectedDelegation>> {
        let chain = Self::get_delegation_chain_from_str(delegation_token)?;
        chain
            .proofs()
            .map(|delegation| {
                Ok(InspectedDelegation {
                    cid: delegation.to_cid().to_string(),
                    issuer: delegation.issuer().to_string(),
                    audience: delegation.audience().to_string(),
                    subject: match delegation.subject() {
                        Subject::Specific(did) => Some(did.to_string()),
                        Subject::Any => None,
                    },
                    command: delegation.command().to_string(),
                    policy: delegation.policy().clone(),
                    not_before: delegation.not_before().map(|time| time.to_unix()),
                    expiration: delegation.expiration().map(|time| time.to_unix()),
                    metadata: serde_json::to_value(delegation.meta())?,
                    nonce: delegation.nonce().to_string(),
                })
            })
            .collect()
    }

    pub fn get_subject_did(&self) -> Result<String> {
        let delegation_chain = Self::get_delegation_chain(self)?;
        if let Some(did) = delegation_chain.subject() {
            Ok(did.to_string())
        } else {
            bail!("Subject should be there")
        }
    }
}

/// Backfill tokens saved before delegation chains and base32 CIDs were used.
pub fn backfill_legacy_tokens(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    backfill_legacy_tokens_in_tx(&tx)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn backfill_legacy_tokens_in_tx(conn: &Connection) -> Result<()> {
    let needs_backfill: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tokens WHERE delegation_chain IS NULL OR cid NOT GLOB 'b*')",
        [],
        |row| row.get(0),
    )?;
    if !needs_backfill {
        return Ok(());
    }

    let rows = {
        let mut stmt = conn.prepare(
            "SELECT id, token, cid, delegation_chain FROM tokens \
             WHERE delegation_chain IS NULL OR cid NOT GLOB 'b*'",
        )?;
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<Vec<u8>>>(3)?,
            ))
        })?
        .collect::<tokio_rusqlite::rusqlite::Result<Vec<_>>>()?
    };

    for (id, token, cid, chain_bytes) in rows {
        let (canonical_cid, chain_bytes) = if let Some(chain_bytes) = chain_bytes {
            (cid.parse::<cid::Cid>()?.to_string(), chain_bytes)
        } else {
            let delegation_bytes = data_encoding::BASE64
                .decode(token.as_bytes())
                .context("Invalid legacy delegation token")?;
            let chain = DelegationChain::from_delegation_bytes(vec![delegation_bytes])?;
            (chain.proof_cids()[0].to_string(), chain.to_bytes()?)
        };

        conn.execute(
            "UPDATE tokens SET cid = ?1, delegation_chain = ?2 WHERE id = ?3",
            params![canonical_cid, chain_bytes, id],
        )?;
    }
    Ok(())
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

#[derive(Debug, Deserialize, Serialize, PartialEq, Clone)]
pub enum TokenType {
    // powerline capabilities
    Linked,
    Peer,
}

#[derive(Default)]
pub struct TokenQueryOptions {
    pub issuer_did: Option<String>,
    pub aud_did: Option<String>,
    pub token_type: Option<TokenType>,
}

impl TokenQueryOptions {
    pub fn is_empty(&self) -> bool {
        self.issuer_did.is_none() && self.aud_did.is_none() && self.token_type.is_none()
    }
}

impl core::error::Error for SameDidDelegation {}

impl std::fmt::Display for SameDidDelegation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cannot delegate to oneself")
    }
}

/// Create a Token which has ucan token string for the given `aud_did` with the given `Capability`
pub async fn create_token(
    params: TokenCreateRequest,
    common_db_conn: tokio_rusqlite::Connection,
) -> Result<Token> {
    let user = common_db_conn
        .call(|conn| get_current_user(conn))
        .await
        .map_err(call_error)?;

    validate_delegation_target(&user.user_id, &params.aud_did)?;
    let app_name = get_app_name();
    let signing_key = get_signing_key(&app_name, &user.user_id)
        .map_err(|e| anyhow!("Failed to process the key from keychain: {}", e))?;
    let keyexport = KeyExport::from(&signing_key.to_bytes());
    let issuer: Ed25519Signer = Ed25519Signer::import(keyexport)
        .await
        .map_err(|_| anyhow!("Failed to convert the key to Ed25519"))?;
    log::info!("issuer did {}", issuer.ed25519_did());

    let token = generate_delegation_token(issuer, params, common_db_conn).await?;
    Ok(token)
}

fn get_last_delegation(delegation_chain: &DelegationChain) -> Result<Delegation<Ed25519Signature>> {
    let delegations = delegation_chain
        .proofs()
        .collect::<Vec<&Delegation<AnySignature>>>();
    if let Some(last_delegation) = delegations.last() {
        serde_ipld_dagcbor::from_slice(last_delegation.encoded()).context("Invalid Delegation")
    } else {
        bail!("No leaf delegation found")
    }
}

pub async fn add_token(
    delegation_chain_token: &str,
    db_conn: tokio_rusqlite::Connection,
    nickname: Option<&str>,
) -> Result<Token> {
    let delegation_chain = Token::get_delegation_chain_from_str(delegation_chain_token)?;

    info!(
        "{:#?}",
        Token::inspect_delegation_chain(delegation_chain_token)?
    );
    if delegation_chain
        .expiration()
        .is_none_or(|expiration| expiration <= Timestamp::now())
    {
        bail!("Delegation token has expired or null");
    }

    // get the leaf delegation
    let leaf_delegation = get_last_delegation(&delegation_chain)?;

    // if delegation command list is empty, that means powerline
    let token_type = if leaf_delegation.command().0.is_empty() {
        TokenType::Linked
    } else {
        TokenType::Peer
    };
    let nickname = nickname.map(str::to_owned);
    let token = db_conn
        .call(move |conn| {
            let nick = nickname.as_deref();

            save_token(
                conn,
                leaf_delegation,
                nick,
                token_type,
                Some(delegation_chain.to_bytes()?),
            )
        })
        .await
        .map_err(call_error)?;
    Ok(token)
}
/// Generates a UCAN delegation token and saves it in the DB
async fn generate_delegation_token(
    issuer: Ed25519Signer,
    params: TokenCreateRequest,
    common_db_conn: tokio_rusqlite::Connection,
) -> Result<Token> {
    if params.expiration_from_now_secs == 0 {
        return Err(anyhow!(
            "Token expiration must be greater than zero seconds"
        ));
    }
    let expiration = SystemTime::now()
        .checked_add(Duration::from_secs(params.expiration_from_now_secs))
        .ok_or_else(|| anyhow!("Token expiration is too large"))?;

    let aud_did = Did::from_str(&params.aud_did)?;
    let subject = Subject::Specific(Did::from_str(&issuer.ed25519_did().to_string())?);
    let (commands, predicates, token_type) = generate_commands_and_predicates(params.capability);
    let delegation = DelegationBuilder::<Ed25519Signature>::new()
        .issuer(issuer)
        .audience(&aud_did)
        .subject(subject)
        .policy(predicates)
        .not_before(Timestamp::now())
        .expiration(Timestamp::new(expiration)?)
        .command(commands)
        .try_build()
        .await
        .map_err(|e| anyhow!("Generating delegation token failed due to {}", e))?;

    // if we are creating a Linked Token then don't set a nickname, since we anyway get the reverse delegation token from the peer, so nickname can be derived then. This also prevents overwriting peer nickname with ours during reverse delegation during the link process
    let nickname = if matches!(token_type, TokenType::Linked) {
        None
    } else {
        params.aud_nickname
    };

    let delegation_chain =
        DelegationChain::from_delegation_bytes(vec![delegation.encoded().to_vec()])?;

    let delegation_token = common_db_conn
        .call(move |conn| {
            let nick = nickname.as_deref();
            save_token(
                conn,
                delegation,
                nick,
                token_type,
                Some(delegation_chain.to_bytes()?),
            )
        })
        .await
        .map_err(call_error)?;

    Ok(delegation_token)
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

/// Saves the token and also tries to create the peer mentioned in the
/// delegation
fn save_token<S: Signature>(
    conn: &Connection,
    delegation: Delegation<S>,
    nickname: Option<&str>,
    token_type: TokenType,

    delegation_chain: Option<Vec<u8>>,
) -> Result<Token> {
    let issuer_did = delegation.issuer().did();
    let aud_did = delegation.audience().did();
    let token_cid = delegation.to_cid().to_string();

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
            "INSERT INTO tokens (
                id, did, token, cid, created_at, updated_at, type, aud_did,
                nickname, delegation_chain
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT(did, aud_did) WHERE type = 'linked' DO UPDATE SET
                token = ?3,
                updated_at = ?6,
                cid = ?4,
                nickname = ?9,
                delegation_chain = ?10
            ON CONFLICT(cid) DO UPDATE SET
                updated_at = excluded.updated_at,
                nickname = COALESCE(excluded.nickname, tokens.nickname),
                delegation_chain = COALESCE(excluded.delegation_chain, tokens.delegation_chain)",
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
            nickname,
            delegation_chain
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
    token: Token,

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

    generate_invocation_token(issuer, token, capability).await
}

async fn generate_invocation_token(
    issuer: Ed25519Signer,

    token: Token,
    capability: Capability,
) -> Result<String> {
    let (commands, _predicates, _token_type) = generate_commands_and_predicates(capability);

    let delegation_chain = token.get_delegation_chain()?;

    let Some(sub) = delegation_chain.subject() else {
        bail!("Subject cannot be empty")
    };
    let Some(exp) = delegation_chain.expiration() else {
        bail!("Expiration is mandatory")
    };
    let invocation = InvocationBuilder::<Ed25519Signature>::new()
        .issuer(issuer)
        .audience(sub)
        .subject(sub)
        .command(commands)
        .expiration(exp)
        .proofs(
            delegation_chain
                .proof_cids()
                .iter()
                .map(|c| c.to_owned())
                .collect(),
        )
        .try_build()
        .await?;

    let inv_bytes = serde_ipld_dagcbor::to_vec(&invocation)?;
    let invocation_anysig: Invocation<AnySignature> = serde_ipld_dagcbor::from_slice(&inv_bytes)?;
    let invocation_chain =
        InvocationChain::new(invocation_anysig, delegation_chain.export().collect());

    let inv_container_bytes =
        Container::from(&invocation_chain).encode(dialog_ucan::Tag::Base64)?;

    String::from_utf8(inv_container_bytes).map_err(Into::into)
}
pub async fn verify_invocation(
    invocation: InvocationChain<AnySignature>,
    db_conn: tokio_rusqlite::Connection,
) -> Result<TimeRange> {
    process_invocation_verification(invocation, db_conn).await
}

pub fn parse_invocation_token(invocation_token: &str) -> Result<InvocationChain<AnySignature>> {
    let inv_chain_container = Container::decode(invocation_token.as_bytes())?;
    InvocationChain::try_from(inv_chain_container).map_err(Into::into)
}

async fn process_invocation_verification(
    invocation_chain: InvocationChain<AnySignature>,
    db_conn: tokio_rusqlite::Connection,
) -> Result<TimeRange> {
    let env = Environment::new(
        invocation_chain.proof_store(),
        DidKeyResolver,
        UnverifiedRevocations,
    );

    let Some(root_cid) = invocation_chain.proofs().first() else {
        bail!("root cid missing")
    };

    let rcid = root_cid.to_string();
    let root_delegation = db_conn
        .call(move |conn| fetch_token_by_cid(&rcid, conn))
        .map_err(call_error)
        .await?;

    if root_delegation.is_none() {
        bail!("Root delegation is not available locally, invocation failed")
    }
    let ctx = VerificationContext::at(&env, Some(Timestamp::now()));

    match invocation_chain.verify(&ctx).await {
        Ok(res) => Ok(res),
        Err(err) => {
            warn!("Invocation verification failed due to {:?}", err);
            Err(err.into())
        }
    }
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

pub fn fetch_tokens(conn: &Connection, filter: TokenQueryOptions) -> Result<Vec<Token>> {
    let mut final_query: String = String::from("");

    let base_query = "SELECT id, did, token, cid, created_at, updated_at, type, aud_did, nickname, delegation_chain FROM tokens";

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

            delegation_chain: row.get(9)?,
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

/// Fetch the tokens with given issuer_did and that are linked
pub fn fetch_current_device_linked_token(conn: &Connection, issuer_did: &str) -> Result<Token> {
    let user = get_current_user(conn)?;
    let tokens = fetch_tokens(
        conn,
        TokenQueryOptions {
            issuer_did: Some(issuer_did.to_string()),
            token_type: Some(TokenType::Linked),
            aud_did: Some(user.user_id),
        },
    )?;
    if tokens.is_empty() {
        bail!("No linked token available issued by {}", issuer_did)
    } else {
        Ok(tokens[0].clone())
    }
}

mod base64_option {
    use dialog_ucan::Container;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(value: &Option<Vec<u8>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(bytes) => {
                let encoded = Container::from_bytes(bytes)
                    .and_then(|c| c.encode(dialog_ucan::Tag::Base64))
                    .map_err(serde::ser::Error::custom)?;

                let text = std::str::from_utf8(&encoded).map_err(serde::ser::Error::custom)?;

                serializer.serialize_some(text)
            }
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Vec<u8>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<String>::deserialize(deserializer)?
            .map(|s| {
                Container::decode(s.as_bytes())
                    .and_then(Container::into_bytes)
                    .map_err(serde::de::Error::custom)
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{
        core::account::{
            authz::capability::{SyncCaps, SyncCapsCommand},
            local::{
                UserQueryOptions, create_dummy_user, fetch_users, get_user, get_user_info,
                revoke_peer, save_peer_account_db, tests::setup_db_conn_v2,
            },
        },
        utils::get_seconds_from_timerange,
    };

    use super::*;

    fn tagged_delegation(raw_token: &str) -> String {
        let bytes = data_encoding::BASE64.decode(raw_token.as_bytes()).unwrap();
        let chain = DelegationChain::from_delegation_bytes(vec![bytes]).unwrap();
        let tagged = Container::from(&chain)
            .encode(dialog_ucan::Tag::Base64)
            .unwrap();
        String::from_utf8(tagged).unwrap()
    }

    #[tokio::test]
    async fn inspects_each_delegation_in_chain_order() -> Result<()> {
        let root = Ed25519Signer::import(&[41; 32]).await?;
        let middle = Ed25519Signer::import(&[42; 32]).await?;
        let leaf = Ed25519Signer::import(&[43; 32]).await?;
        let root_did = Did::from_str(&root.ed25519_did().to_string())?;
        let middle_did = Did::from_str(&middle.ed25519_did().to_string())?;
        let leaf_did = Did::from_str(&leaf.ed25519_did().to_string())?;
        let subject = Subject::Specific(root_did.clone());
        let first = DelegationBuilder::<Ed25519Signature>::new()
            .issuer(root.clone())
            .audience(&middle_did)
            .subject(subject.clone())
            .command(vec!["sync".to_owned()])
            .try_build()
            .await?;
        let second = DelegationBuilder::<Ed25519Signature>::new()
            .issuer(middle.clone())
            .audience(&leaf_did)
            .subject(subject)
            .command(vec!["sync".to_owned()])
            .try_build()
            .await?;
        let chain = DelegationChain::from_delegation_bytes(vec![
            first.encoded().to_vec(),
            second.encoded().to_vec(),
        ])?;
        let encoded = String::from_utf8(Container::from(&chain).encode(dialog_ucan::Tag::Base64)?)?;

        let inspection = Token::inspect_delegation_chain(&encoded)?;
        assert_eq!(inspection.len(), 2);
        assert_eq!(inspection[0].cid, first.to_cid().to_string());
        assert_eq!(inspection[1].cid, second.to_cid().to_string());
        assert_eq!(inspection[1].audience, leaf_did.to_string());
        assert_eq!(inspection[1].command, "/sync");
        assert_eq!(inspection[0].subject, Some(root_did.to_string()));
        let json = serde_json::to_value(&inspection)?;
        assert_eq!(json[1]["cid"], second.to_cid().to_string());
        assert!(json.is_array());
        Ok(())
    }

    #[tokio::test]
    async fn backfills_legacy_delegation_chain_and_cid() -> Result<()> {
        let mut conn = crate::core::account::local::tests::setup_db_schema();
        create_dummy_user(&conn, None);
        let signer = Ed25519Signer::import(&[80; 32]).await?;
        let audience = Did::from_str("did:key:z6Mkp1F7iJfUaj8Yp9nBNEvL3pCz42QBHtzaV4JQw3xjn5ww")?;
        let subject = Subject::Specific(Did::from_str(&signer.ed25519_did().to_string())?);
        let (commands, predicates, _) = generate_commands_and_predicates(Capability::All);
        let delegation = DelegationBuilder::<Ed25519Signature>::new()
            .issuer(signer)
            .audience(&audience)
            .subject(subject)
            .policy(predicates)
            .expiration(Timestamp::new(
                SystemTime::now() + Duration::from_secs(3600),
            )?)
            .command(commands)
            .try_build()
            .await?;
        let token = save_token(&conn, delegation, None, TokenType::Linked, None)?;
        let old_cid = token
            .cid
            .parse::<cid::Cid>()?
            .to_string_of_base(cid::multibase::Base::Base64)?;
        conn.execute(
            "UPDATE tokens SET cid = ?1 WHERE id = ?2",
            params![old_cid, token.id],
        )?;

        backfill_legacy_tokens(&mut conn)?;
        let restored = fetch_token_by_cid(&token.cid, &conn)?.unwrap();
        assert_eq!(
            restored.get_delegation_chain()?.proof_cids()[0].to_string(),
            token.cid
        );
        let chain_bytes = restored.delegation_chain.unwrap();

        conn.execute(
            "UPDATE tokens SET cid = ?1 WHERE id = ?2",
            params![old_cid, token.id],
        )?;
        backfill_legacy_tokens(&mut conn)?;
        let restored = fetch_token_by_cid(&token.cid, &conn)?.unwrap();
        assert_eq!(restored.delegation_chain, Some(chain_bytes));
        backfill_legacy_tokens(&mut conn)?;
        Ok(())
    }

    #[test]
    fn create_token_rejects_the_current_user_as_audience() {
        let user_id = "did:key:z6MkpCurrentUser";

        let error = validate_delegation_target(user_id, user_id)
            .expect_err("a user must not delegate a token to itself");

        assert_eq!(error.to_string(), "Cannot delegate to oneself");
    }

    #[test]
    fn token_create_request_rejects_invalid_expiration_values() {
        let valid_request = json!({
            "aud_did": "did:key:z6Mkp1F7iJfUaj8Yp9nBNEvL3pCz42QBHtzaV4JQw3xjn5ww",
            "aud_nickname": null,
            "capability": { "type": "all" },
            "expiration_from_now_secs": 60,
        });
        assert!(serde_json::from_value::<TokenCreateRequest>(valid_request).is_ok());

        for expiration in [json!(-1), json!(1.5), json!("60"), json!(null)] {
            let request = json!({
                "aud_did": "did:key:z6Mkp1F7iJfUaj8Yp9nBNEvL3pCz42QBHtzaV4JQw3xjn5ww",
                "aud_nickname": null,
                "capability": { "type": "all" },
                "expiration_from_now_secs": expiration,
            });

            assert!(
                serde_json::from_value::<TokenCreateRequest>(request).is_err(),
                "expiration {expiration} must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn generate_token_rejects_invalid_expiration() {
        let signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, None);
        let db_conn_async: tokio_rusqlite::Connection = db_conn.common.into();

        for seconds in [0, u64::MAX] {
            let result = generate_delegation_token(
                signer.clone(),
                TokenCreateRequest {
                    aud_did: "did:key:z6Mkp1F7iJfUaj8Yp9nBNEvL3pCz42QBHtzaV4JQw3xjn5ww".to_owned(),
                    aud_nickname: None,
                    capability: Capability::All,
                    expiration_from_now_secs: seconds,
                },
                db_conn_async.clone(),
            )
            .await;

            assert!(result.is_err(), "expiration {seconds} must be rejected");
        }
    }

    #[tokio::test]
    async fn test_generate_token() {
        let signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, None);
        let token = generate_delegation_token(
            signer,
            TokenCreateRequest {
                aud_did: "did:key:z6Mkp1F7iJfUaj8Yp9nBNEvL3pCz42QBHtzaV4JQw3xjn5ww".to_owned(),
                aud_nickname: None,
                capability: Capability::All,
                expiration_from_now_secs: POWERLINE_EXPIRATION_SECS,
            },
            db_conn.common.into(),
        )
        .await;

        assert!(token.is_ok());
        let token = token.unwrap();

        // let del_chain = token.get_delegation_chain().unwrap();
        // del_chain.proof_cids().iter().for_each(|cid| {
        //     println!(
        //         "{}",
        //         cid.to_string_of_base(cid::multibase::Base::Base58Btc)
        //             .unwrap()
        //     )
        // });

        // println!("{}", del_chain.ability());
        // println!("\n{:?}", del_chain);
        // let last_del_cid = del_chain.proof_cids().last().unwrap();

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
        let token = generate_delegation_token(
            signer,
            TokenCreateRequest {
                aud_did: "did:ka".to_owned(),
                aud_nickname: None,
                capability: Capability::All,
                expiration_from_now_secs: POWERLINE_EXPIRATION_SECS,
            },
            db_conn.common.into(),
        )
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
            TokenCreateRequest {
                aud_did: audience_did.to_owned(),
                aud_nickname: Some("alice".to_owned()),
                capability: Capability::Sync(SyncCaps {
                    session_ids: None,
                    command: SyncCapsCommand::Push,
                }),
                expiration_from_now_secs: POWERLINE_EXPIRATION_SECS,
            },
            db.common.into(),
        )
        .await
        .unwrap();

        assert_eq!(token.did, issuer_did);
        assert_eq!(token.aud_did, audience_did);
        assert_eq!(token.nickname.as_deref(), Some("alice"));
        assert!(matches!(token.r#type, TokenType::Peer));

        assert!(token.cid.starts_with('b'));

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
    async fn test_valid_add_token() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ=";

        let db_conn = setup_db_conn_v2();
        let db_conn_async: tokio_rusqlite::Connection = db_conn.common.into();
        let _user = db_conn_async
            .call(|conn| Ok(create_dummy_user(conn, None)))
            .await
            .map_err(call_error);

        let resp = add_token(&tagged_delegation(token), db_conn_async.clone(), None).await;

        assert!(resp.is_ok());
        let token_struct = resp.unwrap();
        assert_eq!(token_struct.token, token);
        assert_eq!(token_struct.r#type, TokenType::Linked);
        let aud_did = token_struct.aud_did.clone();
        let peer = db_conn_async
            .call(move |conn| {
                let aud_ref = aud_did.as_str();
                get_user_info(conn, aud_ref)
            })
            .await
            .map_err(call_error)
            .unwrap();

        assert_eq!(peer.username, None);
        assert!(matches!(peer.account_type, ACCOUNT::PEER));
    }

    #[tokio::test]
    async fn test_valid_add_token_but_with_same_name() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ=";

        let db_conn = setup_db_conn_v2();
        let db_conn_async: tokio_rusqlite::Connection = db_conn.common.into();

        let _user = db_conn_async
            .call(|conn| {
                Ok(create_dummy_user(
                    conn,
                    Some("did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5".to_string()),
                ))
            })
            .await
            .map_err(call_error);

        let resp = add_token(
            &tagged_delegation(token),
            db_conn_async.clone(),
            Some("bunty"),
        )
        .await;

        assert!(resp.is_ok());
        let token_struct = resp.unwrap();
        assert_eq!(token_struct.token, token);
        assert_eq!(token_struct.r#type, TokenType::Linked);
        let aud_did = token_struct.aud_did.clone();
        let peer = db_conn_async
            .call(move |conn| {
                let aud_ref = aud_did.as_str();
                get_user_info(conn, aud_ref)
            })
            .await
            .map_err(call_error)
            .unwrap();

        assert_eq!(peer.username, Some("bunty".to_string()));
        assert!(matches!(peer.account_type, ACCOUNT::PEER));

        let token = "glhARHCdirxNbF0FacMvSW5Se+eNV5yPkVtq9EliSNX879iYM4bZEQwQsDzl5HFFtX8A+ETBX17dz2u3Ihjdqi6rD6JhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4OGRpZDprZXk6ejZNa3FQbnZwMnhFUWFiRlo4bzF2eEFzOUJGVDJkTXVZM0cyaThXdjNKRHNOUDFNY2NtZGEvY2V4cBpszCIRY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUIkXrgZSswKCMsMtZGovTkQ=";

        let resp = add_token(
            &tagged_delegation(token),
            db_conn_async.clone(),
            Some("bunty"),
        )
        .await;

        let peers = db_conn_async
            .call(|conn| {
                fetch_users(
                    conn,
                    UserQueryOptions {
                        user_ids: Some(vec![
                            "did:plc:mbk6wgmxiatotzy5b3q57naw".to_string(),
                            "did:key:z6MkqPnvp2xEQabFZ8o1vxAs9BFT2dMuY3G2i8Wv3JDsNP1M".to_string(),
                        ]),
                        ..Default::default()
                    },
                )
            })
            .await
            .map_err(call_error)
            .unwrap();

        assert!(
            peers
                .iter()
                .any(|p| p.username == Some("bunty".to_string()))
        );
        assert!(peers.iter().any(|p| p.username.is_none()));

        assert!(resp.is_ok())
    }
    #[tokio::test]
    async fn test_add_token_with_none_nickname_does_not_upsert_existing_user() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ=";
        let peer_did = "did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5";

        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, None);
        save_peer_account_db(&db_conn.common, peer_did, "existing-nickname").unwrap();

        let db_conn_async: tokio_rusqlite::Connection = db_conn.common.into();

        add_token(&tagged_delegation(token), db_conn_async.clone(), None)
            .await
            .unwrap();

        let peer = db_conn_async
            .call(move |conn| get_user_info(conn, peer_did))
            .await
            .map_err(call_error)
            .unwrap();
        assert_eq!(peer.username.as_deref(), Some("existing-nickname"));
    }

    #[tokio::test]
    async fn test_revoke_token_deletes_linked_token() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ=";
        let token_bytes = data_encoding::BASE64.decode(token.as_bytes()).unwrap();
        let delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&token_bytes).unwrap();
        let issuer_did = delegation.issuer().did().to_string();

        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, Some(issuer_did.clone()));

        let db_conn_async: tokio_rusqlite::Connection = db_conn.common.into();

        let added_token = add_token(&tagged_delegation(token), db_conn_async.clone(), None)
            .await
            .unwrap();

        db_conn_async
            .call(move |conn| {
                assert_eq!(fetch_linked_tokens(conn, &issuer_did)?.len(), 1);
                assert!(get_user(conn, &added_token.aud_did)?.is_some());
                revoke_peer(&added_token.aud_did, conn)?;
                assert!(get_user(conn, &added_token.aud_did)?.is_none());
                assert!(fetch_linked_tokens(conn, &issuer_did)?.is_empty());
                Ok::<_, anyhow::Error>(())
            })
            .await
            .map_err(call_error)
            .unwrap();
    }

    #[test]
    fn test_revoke_token_returns_error_when_linked_token_is_missing() {
        let db_conn = setup_db_conn_v2();

        let result = revoke_peer("did:key:missing-peer", &db_conn.common);

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_fetching_linked_tokens() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ=";

        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, None);
        let db_conn_async: tokio_rusqlite::Connection = db_conn.common.into();

        let resp = add_token(&tagged_delegation(token), db_conn_async.clone(), None).await;
        println!("{:?}", resp);

        assert!(resp.is_ok());

        let _users = db_conn_async
            .call(|conn| fetch_users(conn, UserQueryOptions::default()))
            .await
            .map_err(call_error)
            .unwrap();

        let token_struct = resp.unwrap();
        assert_eq!(token_struct.token, token);
        assert_eq!(token_struct.r#type, TokenType::Linked);
        let linked_tokens = db_conn_async
            .call(|conn| {
                fetch_linked_tokens(
                    conn,
                    "did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5",
                )
            })
            .await
            .map_err(call_error)
            .unwrap();

        assert_eq!(linked_tokens.len(), 1)
    }

    #[tokio::test]
    async fn test_valid_add_token_multiple_same_did_aud_did() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ=";

        let did = "did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5";
        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, None);
        let db_conn_async: tokio_rusqlite::Connection = db_conn.common.into();

        let resp = add_token(&tagged_delegation(token), db_conn_async.clone(), None).await;

        assert!(resp.is_ok());

        assert_eq!(resp.unwrap().token, token);

        let tokenb = "glhACMCMJFAYFQBP/AwhUuH6A1B5eQWo1EWBg5X8B5CXAyDAb/LhTSM6ndct/N/0rz2K2tdOLkUFAkowwR4sd02zCKJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SJYY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUFSdn3+p0ErihX4qr3oZZFo=";

        let _resp = add_token(&tagged_delegation(tokenb), db_conn_async.clone(), None).await;

        let added_tokens = db_conn_async
            .call(move |conn| fetch_delegated_tokens(did, conn, Some(TokenType::Linked)))
            .await
            .map_err(call_error)
            .unwrap();

        assert_eq!(added_tokens[0].token, tokenb);
    }

    #[tokio::test]
    async fn test_valid_add_token_multiple_same_did_aud_did_not_linked_device() {
        let token = "glhADK2Ve9OyeCax365HyOtRP7y0H1qqfnZJjF8K2lcmCG5ludHKvWV7veoTTM0cuaqtkA+nNWrSVcexHrBobVCIBaJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZHEvcmVtb3RlX2luZmVyZW5jZWNleHAabKS2P2Npc3N4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1Y3BvbIBjc3VieDhkaWQ6a2V5Ono2TWtxa1BZVTNlVVNzN1BnNE5zU1ROYm05aEtaNE1VOTk3d0tGYkJ3dDlnRDVrNWVub25jZVCrDOFqEFvQ8bt4XBtHe9Bn";

        let did = "did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5";
        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, None);
        let db_conn_async: tokio_rusqlite::Connection = db_conn.common.into();

        let resp = add_token(&tagged_delegation(token), db_conn_async.clone(), None).await;

        assert!(resp.is_ok());

        let token_struct = resp.unwrap();
        assert_eq!(token_struct.r#type, TokenType::Peer);
        assert_eq!(token_struct.token, token);

        let tokenb = "glhAUlzEEyhWb4rmH/P0tjNv0cdxjSpZ2c4KiNhgOyRp06Kfps9pmUowDtLXUi+cpqO78AO8zQGHeMZIxDU++oBADaJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZHEvcmVtb3RlX2luZmVyZW5jZWNleHAabKS2dGNpc3N4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1Y3BvbIBjc3VieDhkaWQ6a2V5Ono2TWtxa1BZVTNlVVNzN1BnNE5zU1ROYm05aEtaNE1VOTk3d0tGYkJ3dDlnRDVrNWVub25jZVDLlcBTLJtaix333xmQXf5E";

        let _resp = add_token(&tagged_delegation(tokenb), db_conn_async.clone(), None).await;

        let added_tokens = db_conn_async
            .call(move |conn| fetch_delegated_tokens(did, conn, Some(TokenType::Peer)))
            .await
            .map_err(call_error)
            .unwrap();
        assert_eq!(added_tokens[1].token, tokenb);
    }
    #[tokio::test]
    async fn test_invalid_token_in_add_token() {
        let token = "glhAPHPmeDM0le3YVN4oBkDEg6Yz0lqOIRo5HqkUQbbv3Kdh1jvig7YhpfC9fSO8FXaDP1MZXnz+nnuAT/YfwJ/KAqJhaEg0Ae0B7QETcXN1Y2FuL2RsZ0AxLjAuMC1yYy4xp2NhdWR4IGRpZDpwbGM6bWJrNndnbXhpYXRvdHp5NWIzcTU3bmF3Y2NtZGEvY2V4cBp87SFjY2lzc3g4ZGlkOmtleTp6Nk1rcWtQWVUzZVVTczdQZzROc1NUTmJtOWhLWjRNVTk5N3dLRmJCd3Q5Z0Q1azVjcG9sgGNzdWJ4OGRpZDprZXk6ejZNa3FrUFlVM2VVU3M3UGc0TnNTVE5ibTloS1o0TVU5OTd3S0ZiQnd0OWdENWs1ZW5vbmNlUEHHpLSbdxgpK1QfeHvBxmQ";

        let db_conn = setup_db_conn_v2();

        let resp = add_token(token, db_conn.common.into(), None).await;

        assert!(resp.is_err());
    }

    #[tokio::test]
    async fn add_token_rejects_expired_delegation_without_saving_it() {
        let signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let subject = Subject::Specific(Did::from_str(&signer.ed25519_did().to_string()).unwrap());
        let audience =
            Did::from_str("did:key:z6Mkp1F7iJfUaj8Yp9nBNEvL3pCz42QBHtzaV4JQw3xjn5ww").unwrap();
        let (commands, predicates, _) = generate_commands_and_predicates(Capability::All);
        let delegation = DelegationBuilder::<Ed25519Signature>::new()
            .issuer(signer)
            .audience(&audience)
            .subject(subject)
            .policy(predicates)
            .expiration(Timestamp::new(SystemTime::now() - Duration::from_secs(60)).unwrap())
            .command(commands)
            .try_build()
            .await
            .unwrap();
        let token = data_encoding::BASE64.encode(&serde_ipld_dagcbor::to_vec(&delegation).unwrap());

        let db = setup_db_conn_v2();
        let _user = create_dummy_user(&db.common, None);
        let db_conn: tokio_rusqlite::Connection = db.common.into();

        let error = add_token(&tagged_delegation(&token), db_conn.clone(), None)
            .await
            .unwrap_err();

        assert_eq!(error.to_string(), "Delegation token has expired or null");
        let saved_tokens = db_conn
            .call(|conn| fetch_tokens(conn, TokenQueryOptions::default()))
            .await
            .unwrap();
        assert!(saved_tokens.is_empty());
    }

    #[tokio::test]
    async fn add_token_rejects_unbounded_delegation_without_saving_it() {
        let signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let subject = Subject::Specific(Did::from_str(&signer.ed25519_did().to_string()).unwrap());
        let audience =
            Did::from_str("did:key:z6Mkp1F7iJfUaj8Yp9nBNEvL3pCz42QBHtzaV4JQw3xjn5ww").unwrap();
        let (commands, predicates, _) = generate_commands_and_predicates(Capability::All);
        let delegation = DelegationBuilder::<Ed25519Signature>::new()
            .issuer(signer)
            .audience(&audience)
            .subject(subject)
            .policy(predicates)
            .command(commands)
            .try_build()
            .await
            .unwrap();
        let token = data_encoding::BASE64.encode(&serde_ipld_dagcbor::to_vec(&delegation).unwrap());

        let db = setup_db_conn_v2();
        let _user = create_dummy_user(&db.common, None);
        let db_conn: tokio_rusqlite::Connection = db.common.into();

        let error = add_token(&tagged_delegation(&token), db_conn.clone(), None)
            .await
            .unwrap_err();

        assert_eq!(error.to_string(), "Delegation token has expired or null");
        let saved_tokens = db_conn
            .call(|conn| fetch_tokens(conn, TokenQueryOptions::default()))
            .await
            .unwrap();
        assert!(saved_tokens.is_empty());
    }

    #[tokio::test]
    async fn test_invocation_verification() {
        let db_conn = setup_db_conn_v2();
        let issued_signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let audience_signer = Ed25519Signer::import(&[100; 32]).await.unwrap();
        let _user = create_dummy_user(&db_conn.common, None);
        let db_conn_async: tokio_rusqlite::Connection = db_conn.common.into();
        let token_delegated = generate_delegation_token(
            issued_signer,
            TokenCreateRequest {
                aud_did: audience_signer.ed25519_did().to_string(),
                aud_nickname: None,
                capability: Capability::All,
                expiration_from_now_secs: POWERLINE_EXPIRATION_SECS,
            },
            db_conn_async.clone(),
        )
        .await
        .unwrap();

        let token_delegated_in_bytes = data_encoding::BASE64
            .decode(token_delegated.token.clone().as_bytes())
            .unwrap();
        let _delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&token_delegated_in_bytes).unwrap();

        let invocation_token =
            generate_invocation_token(audience_signer, token_delegated, Capability::All)
                .await
                .unwrap();

        let inv = parse_invocation_token(&invocation_token).unwrap();
        assert!(
            process_invocation_verification(inv, db_conn_async)
                .await
                .is_ok()
        );
    }

    #[test]
    fn test_caps_structs() {
        let caps = json!({"type": "sync", "command": "all"});

        let _cap_s: Capability = serde_json::from_value(caps).unwrap();
    }

    #[tokio::test]
    async fn test_invocation_verification_w_escalated_command() {
        let db_conn = setup_db_conn_v2();
        let issued_signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let audience_signer = Ed25519Signer::import(&[100; 32]).await.unwrap();

        let _user = create_dummy_user(&db_conn.common, None);
        let db_conn_async: tokio_rusqlite::Connection = db_conn.common.into();
        let token_delegated = generate_delegation_token(
            issued_signer,
            TokenCreateRequest {
                aud_did: audience_signer.ed25519_did().to_string(),
                aud_nickname: None,
                capability: Capability::Sync(SyncCaps {
                    session_ids: None,
                    command: SyncCapsCommand::All,
                }),
                expiration_from_now_secs: POWERLINE_EXPIRATION_SECS,
            },
            db_conn_async.clone(),
        )
        .await
        .unwrap();

        let token_delegated_in_bytes = data_encoding::BASE64
            .decode(token_delegated.token.clone().as_bytes())
            .unwrap();
        let _delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&token_delegated_in_bytes).unwrap();

        let invocation_token =
            generate_invocation_token(audience_signer, token_delegated, Capability::All)
                .await
                .unwrap();

        let inv = parse_invocation_token(&invocation_token).unwrap();

        assert!(
            process_invocation_verification(inv, db_conn_async)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_valid_delegation_for_inv() {
        let db_conn = setup_db_conn_v2();
        let issued_signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let audience_signer = Ed25519Signer::import(&[100; 32]).await.unwrap();

        // let clarke_signer = Ed25519Signer::import(&[100; 32]).await.unwrap();

        let _user = create_dummy_user(&db_conn.common, None);
        let db_conn_async: tokio_rusqlite::Connection = db_conn.common.into();

        let token_delegated = generate_delegation_token(
            issued_signer,
            TokenCreateRequest {
                aud_did: audience_signer.ed25519_did().to_string(),
                aud_nickname: None,
                capability: Capability::Sync(SyncCaps {
                    session_ids: None,
                    command: SyncCapsCommand::Pull,
                }),
                expiration_from_now_secs: POWERLINE_EXPIRATION_SECS,
            },
            db_conn_async.clone(),
        )
        .await
        .unwrap();

        let chain_str = token_delegated.encode_delegation_chain().unwrap();
        let inspected = Token::inspect_delegation_chain(&chain_str).unwrap();
        println!("{:#?}", inspected);
        for (capability, expected_valid) in [
            (
                Capability::Sync(SyncCaps {
                    session_ids: None,
                    command: SyncCapsCommand::All,
                }),
                false,
            ),
            (
                Capability::Sync(SyncCaps {
                    session_ids: None,
                    command: SyncCapsCommand::Pull,
                }),
                true,
            ),
            (Capability::All, false),
        ] {
            let invocation = generate_invocation_token(
                audience_signer.clone(),
                token_delegated.clone(),
                capability,
            )
            .await
            .unwrap();
            let chain = parse_invocation_token(&invocation).unwrap();
            assert_eq!(
                verify_invocation(chain, db_conn_async.clone())
                    .await
                    .is_ok(),
                expected_valid
            );
        }

        // let token_delegated_aud_clarke = generate_delegation_token(
        //     audience_signer,
        //     TokenCreateRequest {
        //         aud_did: clarke_signer.ed25519_did().to_string(),
        //         aud_nickname: None,
        //         capability: Capability::Sync(SyncCaps {
        //             session_ids: None,
        //             command: SyncCapsCommand::Pull,
        //         }),
        //         expiration_from_now_secs: POWERLINE_EXPIRATION_SECS,
        //     },
        //     db_conn_async.clone(),
        // )
        // .await
        // .unwrap();
    }

    #[tokio::test]
    async fn test_valid_delegation_expiry_for_inv() {
        let db_conn = setup_db_conn_v2();
        let issued_signer = Ed25519Signer::import(&[80; 32]).await.unwrap();
        let audience_signer = Ed25519Signer::import(&[100; 32]).await.unwrap();

        let common_conn_clone: tokio_rusqlite::Connection = db_conn.common.into();
        let _user = common_conn_clone
            .call(|conn| Ok(create_dummy_user(conn, None)))
            .await
            .map_err(call_error)
            .unwrap();

        let token_delegated = generate_delegation_token(
            issued_signer,
            TokenCreateRequest {
                aud_did: audience_signer.ed25519_did().to_string(),
                aud_nickname: None,
                capability: Capability::Sync(SyncCaps {
                    session_ids: None,
                    command: SyncCapsCommand::Pull,
                }),
                expiration_from_now_secs: 300,
            },
            common_conn_clone.clone(),
        )
        .await
        .unwrap();

        let token_delegated_in_bytes = data_encoding::BASE64
            .decode(token_delegated.token.clone().as_bytes())
            .unwrap();
        let _delegation: Delegation<Ed25519Signature> =
            serde_ipld_dagcbor::from_slice(&token_delegated_in_bytes).unwrap();

        let inv_token = generate_invocation_token(
            audience_signer,
            token_delegated,
            Capability::Sync(SyncCaps {
                session_ids: None,
                command: SyncCapsCommand::Pull,
            }),
        )
        .await
        .unwrap();
        println!("inv token {}", inv_token);
        let inv = parse_invocation_token(&inv_token).unwrap();
        let tr = verify_invocation(inv, common_conn_clone.clone())
            .await
            .unwrap();

        let seconds_remaining = get_seconds_from_timerange(tr).unwrap();
        assert!(seconds_remaining > 0 && seconds_remaining <= 300);
    }
}
