//! Chats.rs
//!
//! Stuff related to chats with the models
//!

use std::collections::HashMap;
use std::str::FromStr;

use crate::core::account::local::User;
use crate::core::agent::types::{PiMsgContent, PiMsgEvent};
use crate::core::storage::db::get_db_conn;
use crate::utils::get_unix_time_now;
use crate::utils::lexicons::{SessionSnapshotRecord, Turn};
use crate::utils::modelfile::Role;
use anyhow::{Context, Result, anyhow};
use log::{info, warn};
use tokio::sync::mpsc::{self, Sender};
use tokio::sync::oneshot;
use tokio_rusqlite::rusqlite::types::FromSqlError;
use tokio_rusqlite::rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;
// model the chats table

// Foreign types on foreign traits, lul
// someday we can do this for traits sake
// https://dev.to/iprosk/generics-in-rust-murky-waters-of-implementing-foreign-traits-on-foreign-types-584n

// impl FromSql for Uuid {
//     fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
//         let value_str = String::column_result(value)?;
//         Uuid::from_str(&value_str).map_err(|_| FromSqlError::InvalidType)
//     }
// }

#[derive(serde::Serialize, Clone, Debug)]
pub struct Message {
    pub r#type: String,
    pub role: Role,
    pub content: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone)]
pub struct Chats {
    pub id: String,
    pub content: String,
    // The id of the responses api obj
    response_id: Option<String>,
    // The Model chat user role
    pub role: Role,
    user_id: String,
    // The parent Id of a model's reply
    context_id: Option<String>,
    created_at: u64,
    updated_at: u64,
    row_counter: i64,
    session_id: String,
    model_name: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub created_at: u64,
    creator_id: String,
    pub snapshot: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ChatResponse {
    // text content
    pub input: String,
    pub session_id: String,
    pub role: Role,
    pub parent_chat_id: Option<String>,
    pub model_used: String,
}

type Responder<T> = oneshot::Sender<T>;
pub enum SyncOp {
    GetLastRowCounter {
        user_id: String,
        resp: Responder<Result<i64>>,
    },
    GetEncodedData {
        user_id: String,
        last_row_counter: i64,
        resp: Responder<Result<Vec<u8>>>,
    },
    ApplyDelta {
        delta: Vec<u8>,
        resp: Responder<Result<()>>,
    },
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct DeltaChat {
    pub chats: Vec<Chats>,
    pub sessions: Vec<Session>,
}

pub fn save_chat(conn: &Connection, user: &User, chat_resp: ChatResponse) -> Result<Chats> {
    let row_counter = get_last_row_counter(conn, &user.user_id)?;
    let chat = Chats {
        id: Uuid::now_v7().to_string(),
        user_id: user.user_id.clone(),
        content: chat_resp.input,
        response_id: None,
        role: chat_resp.role,
        context_id: chat_resp.parent_chat_id,
        created_at: get_unix_time_now(),
        updated_at: get_unix_time_now(),
        row_counter: row_counter + 1,
        session_id: chat_resp.session_id,
        model_name: chat_resp.model_used,
    };

    conn.execute("insert into chats(id, user_id, content, resp_id, role, context_id, created_at, updated_at, row_counter, session_id, model_name) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)", (&chat.id.to_string(), &chat.user_id, &chat.content, &chat.response_id, Into::<String>::into(chat.role),  &chat.context_id, &chat.created_at.to_string(), &chat.updated_at.to_string(), &chat.row_counter, &chat.session_id, &chat.model_name))?;

    Ok(chat)
}

/// Saves the first message of a session together with the session itself, in one
/// transaction, so a failed save never leaves an empty session behind
pub fn save_first_chat(
    conn: &Connection,
    user: &User,
    session_name: &str,
    chat_resp: ChatResponse,
) -> Result<Chats> {
    let txn = conn.unchecked_transaction()?;
    create_session(&txn, &chat_resp.session_id, session_name, &user.user_id)?;
    let chat = save_chat(&txn, user, chat_resp)?;
    txn.commit()?;

    Ok(chat)
}

// skips duplicates from older clients that still call session/chat
pub fn save_chat_once(conn: &Connection, user: &User, chat_resp: ChatResponse) -> Result<Chats> {
    match last_chat_of_session(conn, &chat_resp.session_id)? {
        Some(last) if last.role == chat_resp.role && last.content == chat_resp.input => Ok(last),
        _ => save_chat(conn, user, chat_resp),
    }
}

fn last_chat_of_session(conn: &Connection, session_id: &str) -> Result<Option<Chats>> {
    let query = "select id, user_id, content, resp_id, role, context_id, created_at, updated_at , row_counter, session_id, model_name from chats where session_id = ?1 order by id desc limit 1";
    Ok(fetch_delta_chats(conn, query, vec![("?1", session_id)])?
        .chats
        .pop())
}

/// Turn waiting for its reply
#[derive(Debug)]
pub struct OpenTurn {
    session_id: String,
    model: String,
    prompt: String,
    prompt_chat_id: String,
}

/// First message also creates the session
pub fn save_prompt(
    conn: &Connection,
    user: &User,
    session_id: &str,
    model: &str,
    prompt: &str,
) -> Result<OpenTurn> {
    let last = last_chat_of_session(conn, session_id)?;
    let chat = ChatResponse {
        input: prompt.to_owned(),
        session_id: session_id.to_owned(),
        role: Role::User,
        parent_chat_id: last.as_ref().map(|last| last.id.clone()),
        model_used: model.to_owned(),
    };
    let saved = match last {
        Some(_) => save_chat_once(conn, user, chat)?,
        None => save_first_chat(conn, user, prompt, chat)?,
    };

    Ok(OpenTurn {
        session_id: session_id.to_owned(),
        model: model.to_owned(),
        prompt: prompt.to_owned(),
        prompt_chat_id: saved.id,
    })
}

// saves the reply text and adds Pi's messages to the snapshot
pub fn save_reply(
    conn: &Connection,
    user: &User,
    turn: OpenTurn,
    mut messages: Vec<PiMsgEvent>,
) -> Result<()> {
    let mut snapshot = snapshot_before_turn(conn, &turn)?;
    // snapshot keeps the typed message
    if let Some(sent) = messages.iter_mut().find(|msg| msg.role == Role::User) {
        sent.content = vec![text_content(turn.prompt)];
    }
    let reply = reply_text(&messages);
    snapshot.turns.push(Turn {
        api: Some("open-responses".to_owned()),
        provider: Some("tiles".to_owned()),
        model: turn.model.clone(),
        messages,
    });

    let txn = conn.unchecked_transaction()?;
    if !reply.is_empty() {
        let chat = ChatResponse {
            input: reply,
            session_id: turn.session_id.clone(),
            role: Role::Assistant,
            parent_chat_id: Some(turn.prompt_chat_id),
            model_used: turn.model,
        };
        save_chat_once(&txn, user, chat)?;
    }
    update_snapshot(&txn, &turn.session_id, serde_json::to_string(&snapshot)?)?;
    txn.commit()?;

    Ok(())
}

// falls back to a snapshot built from older messages
fn snapshot_before_turn(conn: &Connection, turn: &OpenTurn) -> Result<SessionSnapshotRecord> {
    let delta = fetch_chats_by_session_id(conn, &turn.session_id)?;
    let session = delta
        .sessions
        .first()
        .with_context(|| format!("Session {} is missing", turn.session_id))?;
    if let Some(snapshot) = &session.snapshot {
        return Ok(serde_json::from_str(snapshot)?);
    }
    let earlier = delta
        .chats
        .into_iter()
        .filter(|chat| chat.id < turn.prompt_chat_id);
    Ok(snapshot_of_chats(session, earlier))
}

// same text the app shows for the reply
fn reply_text(messages: &[PiMsgEvent]) -> String {
    let texts: Vec<String> = messages
        .iter()
        .filter(|msg| msg.role == Role::Assistant)
        .map(|msg| {
            msg.content
                .iter()
                .filter(|part| part.r#type == "text")
                .filter_map(|part| part.text.as_deref())
                .collect::<String>()
        })
        .filter(|text| !text.is_empty())
        .collect();
    texts.join("\n\n")
}

fn text_content(text: String) -> PiMsgContent {
    PiMsgContent {
        r#type: "text".to_owned(),
        text: Some(text),
        thinking: None,
        arguments: None,
        name: None,
    }
}

/// Returns the `id` of the last entry of the given user_id
/// Used as the offset point for fetching the chat delta from the user_id
pub fn get_last_entry_id(conn: &Connection, user_id: &str) -> Result<Option<Uuid>> {
    match conn.query_row(
        "select id from chats where user_id = ?1 order by id desc limit 1",
        [user_id],
        |row| row.get::<usize, String>(0),
    ) {
        Ok(res) => Uuid::from_str(&res).map_err(Into::into).map(Some),
        Err(tokio_rusqlite::rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(err) => Err(<tokio_rusqlite::rusqlite::Error as Into<anyhow::Error>>::into(err)),
    }
}

/// Returns the `row_counter` of the last entry of the given user_id
/// Used as the offset point for fetching the chat delta from the user_id
pub fn get_last_row_counter(conn: &Connection, user_id: &str) -> Result<i64> {
    match conn.query_row(
        "select max(row_counter) from chats where user_id = ?1",
        [user_id],
        |row| row.get::<usize, i64>(0),
    ) {
        Ok(res) => Ok(res),
        Err(tokio_rusqlite::rusqlite::Error::QueryReturnedNoRows) => Ok(0),
        // It returns NULL, if there are now no rows
        Err(tokio_rusqlite::rusqlite::Error::InvalidColumnType(_, _, _)) => Ok(0),
        Err(err) => Err(<tokio_rusqlite::rusqlite::Error as Into<anyhow::Error>>::into(err)),
    }
}

/// Return a Delta of chats and sessions for the given `user_id` since `last_row_counter`
pub fn get_delta(conn: &Connection, user_id: &str, last_row_couter: i64) -> Result<DeltaChat> {
    let query = "select id, user_id, content, resp_id, role, context_id, created_at, updated_at , row_counter, session_id, model_name from chats where user_id = ?1 and row_counter > ?2 order by id";

    let lrc_str = last_row_couter.to_string();

    let params = vec![("?1", user_id), ("?2", &lrc_str)];
    fetch_delta_chats(conn, query, params)
}

fn fetch_delta_chats(
    conn: &Connection,
    query: &str,
    params: Vec<(&str, &str)>,
) -> Result<DeltaChat> {
    let mut stmt = conn.prepare(query)?;

    let mut session_map: HashMap<String, Session> = HashMap::new();
    let chat_rows = stmt.query_map(params.as_slice(), |row| {
        let id: String = row.get(0)?;
        let role: String = row.get(4)?;
        let created_at: f64 = row.get(6)?;
        let updated_at: f64 = row.get(7)?;
        let resp_id: Option<String> = row.get(3)?;
        let ctx_id = row.get(5)?;
        let model_name_db: Option<String> = row.get(10)?;

        let model_name: String = model_name_db.unwrap_or("".to_owned());

        // This is to handle older versions which can have null session_id in DB
        let session_id_db: Option<String> = row.get(9)?;

        let session_id: String = session_id_db.unwrap_or("".to_owned());

        if !session_id.is_empty() && !session_map.contains_key(&session_id) {
            // lets fetch the session details
            match fetch_session(conn, &session_id) {
                Ok(Some(session)) => {
                    session_map.insert(session_id.clone(), session);
                }
                Ok(None) => warn!("Session {} of a chat does not exist", &session_id),
                Err(err) => {
                    warn!("Fetching session {} failed due to {:?}", &session_id, err);
                }
            }
        }
        Ok(Chats {
            id,
            content: row.get(2)?,
            response_id: resp_id,
            role: Role::from_str(&role).map_err(FromSqlError::other)?,
            user_id: row.get(1)?,
            context_id: ctx_id,
            created_at: created_at as u64,
            updated_at: updated_at as u64,
            row_counter: row.get(8)?,
            session_id,
            model_name,
        })
    })?;

    let mut chats: Vec<Chats> = vec![];

    for chat in chat_rows {
        chats.push(chat?);
    }

    let sessions: Vec<Session> = session_map.into_values().collect();

    Ok(DeltaChat { chats, sessions })
}
pub fn apply_delta(chat_conn: &mut Connection, delta_chats: DeltaChat) -> Result<()> {
    // TODO: Handle primary key conflict, for now reject it (in a way its impossible to have this scenario, and if its occuring then that means
    // some issue in syncing, so ignore it, by rejecting it), later
    // do LWW based on issuer of UCAN
    //

    let chats = delta_chats.chats;
    let sessions = delta_chats.sessions;
    let txn = chat_conn.transaction()?;
    {
        let mut stmt = txn.prepare("insert into chats(id, user_id, content, resp_id, role, context_id, created_at, updated_at, row_counter, session_id, model_name) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)")?;

        for chat in chats {
            match stmt.execute(params![
                &chat.id.to_string(),
                &chat.user_id,
                &chat.content,
                &chat.response_id,
                Into::<String>::into(chat.role),
                &chat.context_id,
                &chat.created_at.to_string(),
                &chat.updated_at.to_string(),
                &chat.row_counter,
                &chat.session_id,
                &chat.model_name
            ]) {
                Err(tokio_rusqlite::rusqlite::Error::SqliteFailure(_, Some(reason)))
                    if reason == "UNIQUE constraint failed: chats.id" =>
                {
                    log::error!(
                        "err in writing row {:?}, already exists, skipping",
                        &chat.id
                    );
                }
                // NOTE: If any other error occurs and write failed we abort the sync, so the the row_counter doesn't get skipped.
                // use RUST_LOG=error tiles to debug the issue
                Err(err) => {
                    log::error!(
                        "err in writing row due to {:?}, Aborting the sync ....",
                        err
                    );
                    break;
                }

                Ok(_) => (),
            }
        }

        // session metadata sync
        let mut session_stmt = txn.prepare(
            "insert into sessions(id, name, created_at, creator_id)  values (?1, ?2, ?3, ?4)",
        )?;

        for session in sessions {
            match session_stmt.execute(params![
                &session.id.to_string(),
                &session.name,
                &session.created_at.to_string(),
                &session.creator_id
            ]) {
                Err(tokio_rusqlite::rusqlite::Error::SqliteFailure(_, Some(reason)))
                    if reason == "UNIQUE constraint failed: sessions.id" =>
                {
                    log::error!(
                        "err in writing row {:?}, already exists, skipping",
                        &session.id
                    );
                }
                // NOTE: If any other error occurs and write failed we abort the sync, so the the row_counter doesn't get skipped.
                // use RUST_LOG=error tiles to debug the issue
                Err(err) => {
                    log::error!(
                        "err in writing row due to {:?}, Aborting the sync during session sync....",
                        err
                    );
                    break;
                }

                Ok(_) => (),
            }
        }
    }
    txn.commit()?;

    Ok(())
}

pub fn get_encoded_delta(
    conn: &Connection,
    user_id: &str,
    last_row_couter: i64,
) -> Result<Vec<u8>> {
    let delta = get_delta(conn, user_id, last_row_couter)?;
    Ok(encode_delta_to_bytes(&delta))
}

/// Spawns a concurrent process that can process DB operations while p2p communication through rust channel communication
///
/// Returns a sender to the caller.
///
/// This is due to the restrictions on sharing around DB references across threads, due to the Connection object being not thread safe
pub fn create_db_channel() -> Sender<SyncOp> {
    let (sender, mut receiver) = mpsc::channel::<SyncOp>(32);

    tokio::spawn(async move {
        let mut chat_db_conn = get_db_conn(&super::storage::db::DBTYPE::CHAT)?;
        info!("DB sync channel ready..");
        while let Some(msg) = receiver.recv().await {
            match msg {
                SyncOp::GetLastRowCounter { user_id, resp } => {
                    let counter = get_last_row_counter(&chat_db_conn, &user_id);
                    resp.send(counter)
                        .map_err(|_op| anyhow!("Error sending counter"))?;
                }
                SyncOp::GetEncodedData {
                    user_id,
                    last_row_counter,
                    resp,
                } => {
                    let encoded_res = get_encoded_delta(&chat_db_conn, &user_id, last_row_counter);
                    resp.send(encoded_res)
                        .map_err(|_op| anyhow!("Error sending encoded_delta"))?;
                }
                SyncOp::ApplyDelta { delta, resp } => {
                    let chat_rows = decode_delta_from_bytes(&delta)?;

                    let apply_res = apply_delta(&mut chat_db_conn, chat_rows);
                    resp.send(apply_res)
                        .map_err(|_| anyhow!("Error sending apply delta response"))?;
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    });
    sender
}

pub fn create_session(conn: &Connection, id: &str, name: &str, user_id: &str) -> Result<Session> {
    // log a warning if session already exists, and skip the conflict

    let mut stmt = conn.prepare(
        "insert into sessions(id, name, creator_id, created_at, snapshot) values (?1, ?2, ?3, ?4, ?5)",
    )?;

    match stmt.execute(params![
        id.to_owned(),
        name.to_owned(),
        user_id.to_owned(),
        get_unix_time_now() as f64,
        None::<String>
    ]) {
        Ok(_res) => fetch_session(conn, id)?
            .ok_or_else(|| anyhow!("Session {id} is missing after writing it")),
        Err(tokio_rusqlite::rusqlite::Error::SqliteFailure(_, Some(reason)))
            if reason == "UNIQUE constraint failed: sessions.id" =>
        {
            warn!("Session entry already exists, skipping");
            fetch_session(conn, id)?
                .ok_or_else(|| anyhow!("Session {id} is missing after writing it"))
        }
        Err(err) => Err(anyhow!("Err inserting due to {}", err)),
    }
}

pub fn fetch_session(conn: &Connection, session_id: &str) -> Result<Option<Session>> {
    let sesh = conn
        .query_row(
            "SELECT id, name, creator_id, created_at, snapshot FROM sessions WHERE id = ?1",
            [session_id],
            |row| {
                Ok(Session {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    creator_id: row.get(2)?,
                    created_at: row.get::<usize, f64>(3)? as u64,
                    snapshot: row.get(4)?,
                })
            },
        )
        .optional()?;
    Ok(sesh)
}

pub fn fetch_sessions(conn: &Connection, limit: Option<u32>) -> Result<Vec<Session>> {
    let query = "select id, name, creator_id, created_at, snapshot from sessions order by created_at desc limit ?1";

    let mut stmt = conn.prepare(query)?;
    let session_rows = stmt.query_map([limit.map_or(25, |v| v)], |row| {
        Ok(Session {
            id: row.get(0)?,
            name: row.get(1)?,
            creator_id: row.get(2)?,
            created_at: row.get::<usize, f64>(3)? as u64,
            snapshot: row.get(4)?,
        })
    })?;

    let mut sessions: Vec<Session> = vec![];

    for session in session_rows {
        sessions.push(session?);
    }
    Ok(sessions)
}

pub fn fetch_models_used_by_session(conn: &Connection, session_id: &str) -> Result<Vec<String>> {
    let query = "select distinct model_name from chats where session_id = ?1";

    let mut stmt = conn.prepare(query)?;
    let model_names_rows = stmt.query_map([session_id], |row| {
        let model_opt: Option<String> = row.get(0)?;
        Ok(model_opt.unwrap_or("".to_owned()))
    })?;

    let mut model_names: Vec<String> = vec![];

    for model_name in model_names_rows {
        if let Ok(model) = model_name
            && !model.is_empty()
        {
            model_names.push(model);
        }
    }
    Ok(model_names)
}
fn encode_delta_to_bytes(delta_chats: &DeltaChat) -> Vec<u8> {
    postcard::to_stdvec(delta_chats).expect("Failed to convert to bytes with postcard")
}

fn decode_delta_from_bytes(bytes: &[u8]) -> Result<DeltaChat> {
    postcard::from_bytes(bytes).map_err(Into::into)
}

pub fn fetch_chats_by_session_id(conn: &Connection, session_id: &str) -> Result<DeltaChat> {
    let query = "select id, user_id, content, resp_id, role, context_id, created_at, updated_at , row_counter, session_id, model_name from chats where session_id = ?1 order by id";

    let params = vec![("?1", session_id)];

    fetch_delta_chats(conn, query, params)
}

/// What a share publishes: the snapshot the REPL keeps, else one made from the saved
/// chats, a turn per prompt. `None` when there's no such session
pub fn session_snapshot(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<SessionSnapshotRecord>> {
    let delta = fetch_chats_by_session_id(conn, session_id)?;
    let Some(session) = delta.sessions.first() else {
        return Ok(None);
    };
    if let Some(snapshot) = &session.snapshot {
        return Ok(Some(serde_json::from_str(snapshot)?));
    }
    Ok(Some(snapshot_of_chats(session, delta.chats)))
}

// one turn per prompt
fn snapshot_of_chats(
    session: &Session,
    chats: impl IntoIterator<Item = Chats>,
) -> SessionSnapshotRecord {
    let mut record = SessionSnapshotRecord::new(&session.name, &session.id);
    for chat in chats {
        let message = PiMsgEvent {
            role: chat.role,
            content: vec![text_content(chat.content)],
            stop_reason: None,
            timestamp: chat.created_at,
            tool_name: None,
        };
        match record.turns.last_mut() {
            Some(turn) if chat.role != Role::User => {
                // a turn is credited to the model that answered
                if chat.role == Role::Assistant {
                    turn.model = chat.model_name;
                }
                turn.messages.push(message);
            }
            _ => record.turns.push(Turn {
                api: Some("open-responses".to_owned()),
                provider: Some("tiles".to_owned()),
                model: chat.model_name,
                messages: vec![message],
            }),
        }
    }
    record
}

pub fn update_snapshot(conn: &Connection, id: &str, snapshot: String) -> Result<Session> {
    let mut stmt = conn.prepare("update sessions set snapshot = ?1 where id = ?2")?;
    match stmt.execute(params![snapshot, id.to_owned(),]) {
        Ok(_res) => fetch_session(conn, id)?
            .ok_or_else(|| anyhow!("Session {id} is missing after writing it")),
        Err(err) => Err(anyhow!("Err updating session snapshot due to {}", err)),
    }
}
#[cfg(test)]
pub mod tests {

    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::utils::modelfile::Role;
    use tokio_rusqlite::rusqlite::Connection;
    use uuid::Uuid;

    use crate::{
        core::{
            account::local::{ACCOUNT, User},
            chats::{
                ChatResponse, apply_delta, create_session, decode_delta_from_bytes,
                encode_delta_to_bytes, fetch_models_used_by_session, fetch_session, get_delta,
                get_last_row_counter, save_chat, save_first_chat, session_snapshot,
                update_snapshot,
            },
        },
        utils::{get_unix_time_now, lexicons::SessionSnapshotRecord, test_logger},
    };

    #[test]
    fn test_valid_input_save_chat() {
        let conn = setup_db_schema();
        let user = create_user();
        let input = "2+2";

        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let chat = save_chat(&conn, &user, chat_response).expect("chat should be saved");

        assert_eq!(chat.user_id, user.user_id);
        assert!(chat.response_id.is_none());
        assert!(chat.context_id.is_none());

        let saved = fetch_saved_chat_row(&conn, &chat.id);
        assert_eq!(saved.content, input);
        assert_eq!(saved.resp_id, None);
        assert_eq!(saved.role, Into::<String>::into(Role::User));
        assert_eq!(saved.user_id, user.user_id);
        assert_eq!(saved.context_id, None);
    }

    #[test]
    fn test_valid_response_save_chat() {
        let conn = setup_db_schema();
        let user = create_user();
        let parent_chat_id = Uuid::now_v7().to_string();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::Assistant,
            parent_chat_id: Some(parent_chat_id.clone()),
            model_used: "gpt-oss".to_owned(),
        };
        let chat = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        assert_eq!(chat.user_id, user.user_id);
        assert_eq!(chat.context_id, Some(parent_chat_id.clone()));

        let saved = fetch_saved_chat_row(&conn, &chat.id);
        assert_eq!(saved.content, input);
        assert_eq!(saved.role, Into::<String>::into(Role::Assistant));
        assert_eq!(saved.user_id, user.user_id);
        assert_eq!(saved.context_id, Some(parent_chat_id.clone()));
    }

    #[test]
    fn test_response_without_parent_chat_id_saves_nil_context() {
        let conn = setup_db_schema();
        let user = create_user();
        let chat_response = ChatResponse {
            input: "".to_owned(),
            session_id: String::from("session_abc"),
            role: Role::Assistant,
            parent_chat_id: Some(Uuid::now_v7().to_string()),
            model_used: "gpt-oss".to_owned(),
        };

        let chat = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        assert!(chat.context_id.is_some());
        let saved = fetch_saved_chat_row(&conn, &chat.id);
        assert_eq!(saved.role, Into::<String>::into(Role::Assistant));
        assert!(saved.context_id.is_some());
    }

    #[test]
    fn test_empty_input_is_saved() {
        let conn = setup_db_schema();
        let user = create_user();
        let chat_response = ChatResponse {
            input: "".to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let chat =
            save_chat(&conn, &user, chat_response).expect("empty content should still be saved");

        let saved = fetch_saved_chat_row(&conn, &chat.id);
        assert_eq!(saved.content, "");
        assert_eq!(saved.role, Into::<String>::into(Role::User));
    }

    #[test]
    fn test_save_chat_errors_when_table_missing() {
        let conn = Connection::open_in_memory().expect("in-memory db should open");
        let user = create_user();
        let chat_response = ChatResponse {
            input: "".to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let result = save_chat(&conn, &user, chat_response);

        assert!(result.is_err());
    }

    #[test]
    fn test_last_row_counter() {
        let conn = setup_db_schema();
        let user = create_user();
        let chat_response = ChatResponse {
            input: "".to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let chat = save_chat(&conn, &user, chat_response).expect("chat should be saved");

        assert_eq!(chat.user_id, user.user_id);
        assert!(chat.response_id.is_none());
        assert!(chat.context_id.is_none());

        let saved = get_last_row_counter(&conn, &user.user_id);
        assert_eq!(saved.unwrap(), 1);
    }

    #[test]
    fn test_get_last_row_counter_without_entry() {
        let conn = setup_db_schema();
        let user = create_user();
        let saved = get_last_row_counter(&conn, &user.user_id);
        assert_eq!(saved.unwrap(), 0)
    }

    #[test]
    fn test_get_delta_diff() {
        let conn = setup_db_schema();
        let user = create_user();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        let delta = get_delta(&conn, &user.user_id, chat_1.row_counter).unwrap();
        assert_eq!(delta.sessions.len(), 0);
        assert_eq!(delta.chats.len(), 3);
    }

    #[test]
    fn test_get_delta_diff_chat_without_sessions() {
        let conn = setup_db_schema();
        let user = create_user();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };

        conn.execute("insert into chats(id, user_id, content, resp_id, role, context_id, created_at, updated_at, row_counter, session_id) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)", (Uuid::now_v7().to_string(), &user.user_id, &chat_response.input, None::<String>, Into::<String>::into(chat_response.role),  &chat_response.parent_chat_id, get_unix_time_now().to_string(), get_unix_time_now().to_string(), 1, None::<String>)).unwrap();

        let delta = get_delta(&conn, &user.user_id, 0).unwrap();
        assert_eq!(delta.sessions.len(), 0);
        assert_eq!(delta.chats.len(), 1);
    }

    #[test]
    fn test_get_delta_diff_empty_last_entry_id() {
        let conn = setup_db_schema();
        let user = create_user();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let _chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        let rows = get_delta(&conn, &user.user_id, 0).unwrap();
        assert_eq!(rows.chats.len(), 4);
    }

    #[test]
    fn test_get_delta_diff_w_same_sessions() {
        let conn = setup_db_schema();
        let user = create_user();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        create_session(&conn, "session_abc", "sesh", &user.user_id).unwrap();
        let _chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        let rows = get_delta(&conn, &user.user_id, 0).unwrap();
        assert_eq!(rows.sessions.len(), 1);
        assert_eq!(rows.chats.len(), 4);
    }

    #[test]
    fn test_get_delta_diff_w_diff_sessions() {
        let conn = setup_db_schema();
        let user = create_user();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        create_session(&conn, "session_abc", "sesh", &user.user_id).unwrap();
        let _chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        create_session(&conn, "session_def", "sesh-2", &user.user_id).unwrap();
        let input = "4+4";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_def"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let _chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        let rows = get_delta(&conn, &user.user_id, 0).unwrap();
        assert_eq!(rows.sessions.len(), 2);
        assert_eq!(rows.chats.len(), 6);
    }
    #[test]
    fn test_get_delta_diff_empty_wrong_user_id() {
        let conn = setup_db_schema();
        let user = create_user();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let _chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        let rows = get_delta(&conn, "", 0).unwrap();
        assert_eq!(rows.chats.len(), 0);
    }

    #[test]
    fn test_apply_delta() {
        let conn = setup_db_schema();
        let mut conn_2 = setup_db_schema();
        let user = create_user();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let _chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        let rows = get_delta(&conn, &user.user_id, 0).unwrap();
        assert_eq!(rows.chats.len(), 4);
        assert!(apply_delta(&mut conn_2, rows).is_ok());
        let rows = get_delta(&conn_2, &user.user_id, 0).unwrap();
        assert_eq!(rows.chats.len(), 4);
        assert!(rows.chats.iter().all(|chat| chat.model_name == "gpt-oss"));
    }

    #[test]
    fn test_save_first_chat_creates_session_and_chat() {
        let conn = setup_db_schema();
        let user = create_user();
        let chat_response = ChatResponse {
            input: "2+2".to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };

        let chat = save_first_chat(&conn, &user, "2+2", chat_response).unwrap();
        let session = fetch_session(&conn, "session_abc").unwrap().unwrap();
        assert_eq!(session.name, "2+2");
        assert_eq!(chat.session_id, "session_abc");
    }

    #[test]
    fn a_chat_without_a_snapshot_is_shared_as_a_turn_per_prompt() {
        let conn = setup_db_schema();
        let user = create_user();
        let turn = |input: &str, role, parent: Option<String>, model: &str| ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role,
            parent_chat_id: parent,
            model_used: model.to_owned(),
        };
        let mut parent = save_first_chat(
            &conn,
            &user,
            "capital of India?",
            turn("capital of India?", Role::User, None, "gemma"),
        )
        .unwrap()
        .id;
        // the last reply came from another model, picked after the prompt was saved
        for (input, role, model) in [
            ("New Delhi", Role::Assistant, "gemma"),
            ("and of France?", Role::User, "gemma"),
            ("Paris", Role::Assistant, "qwen"),
        ] {
            parent = save_chat(&conn, &user, turn(input, role, Some(parent), model))
                .unwrap()
                .id;
        }

        let snapshot = session_snapshot(&conn, "session_abc").unwrap().unwrap();
        assert_eq!(snapshot.name, "capital of India?");
        let turns: Vec<Vec<(Role, String)>> = snapshot
            .turns
            .iter()
            .map(|turn| {
                turn.messages
                    .iter()
                    .map(|message| (message.role, message.content[0].text.clone().unwrap()))
                    .collect()
            })
            .collect();
        assert_eq!(
            turns,
            [
                vec![
                    (Role::User, "capital of India?".to_owned()),
                    (Role::Assistant, "New Delhi".to_owned())
                ],
                vec![
                    (Role::User, "and of France?".to_owned()),
                    (Role::Assistant, "Paris".to_owned())
                ],
            ]
        );
        let models: Vec<&str> = snapshot
            .turns
            .iter()
            .map(|turn| turn.model.as_str())
            .collect();
        assert_eq!(models, ["gemma", "qwen"]);
        assert!(session_snapshot(&conn, "gone").unwrap().is_none());
    }

    #[test]
    fn a_chat_the_repl_kept_a_snapshot_for_is_shared_as_it_is() {
        let conn = setup_db_schema();
        let user = create_user();
        let prompt = ChatResponse {
            input: "hi".to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gemma".to_owned(),
        };
        save_first_chat(&conn, &user, "hi", prompt).unwrap();
        let kept = SessionSnapshotRecord::new("kept by the REPL", "session_abc");
        update_snapshot(&conn, "session_abc", serde_json::to_string(&kept).unwrap()).unwrap();

        let snapshot = session_snapshot(&conn, "session_abc").unwrap().unwrap();
        assert_eq!(snapshot.name, "kept by the REPL");
        assert!(snapshot.turns.is_empty());
    }

    #[test]
    fn test_save_first_chat_leaves_no_session_when_the_chat_fails() {
        let conn = setup_db_schema();
        conn.execute("drop table chats", []).unwrap();
        let user = create_user();
        let chat_response = ChatResponse {
            input: "2+2".to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };

        assert!(save_first_chat(&conn, &user, "2+2", chat_response).is_err());
        assert!(fetch_session(&conn, "session_abc").unwrap().is_none());
    }

    #[test]
    fn test_e2e_delta_roundtrip() {
        let conn = setup_db_schema();
        let mut conn_2 = setup_db_schema();
        let user = create_user();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let _chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        let rows = get_delta(&conn, &user.user_id, 0).unwrap();
        assert_eq!(rows.chats.len(), 4);
        let chat_bytes = encode_delta_to_bytes(&rows);
        let decoded_chat = decode_delta_from_bytes(&chat_bytes).unwrap();
        assert!(apply_delta(&mut conn_2, decoded_chat).is_ok());
        let rows = get_delta(&conn_2, &user.user_id, 0).unwrap();
        assert_eq!(rows.chats.len(), 4);
    }

    #[test]
    fn test_e2e_delta_roundtrip_w_empty_bytes() {
        let conn = setup_db_schema();
        let mut conn_2 = setup_db_schema();
        let user = create_user();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let _chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        let rows = get_delta(&conn, &user.user_id, 4).unwrap();
        assert_eq!(rows.chats.len(), 0);
        let chat_bytes = encode_delta_to_bytes(&rows);
        let decoded_chat = decode_delta_from_bytes(&chat_bytes).unwrap();
        assert!(apply_delta(&mut conn_2, decoded_chat).is_ok());
        let rows = get_delta(&conn_2, &user.user_id, 0).unwrap();
        assert_eq!(rows.chats.len(), 0);
    }

    #[test]
    fn test_non_zero_last_counter_delta() {
        let conn = setup_db_schema();
        let mut _conn_2 = setup_db_schema();
        let user = create_user();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let rows = get_delta(&conn, &user.user_id, chat_1.row_counter).unwrap();
        assert_eq!(rows.chats.len(), 3);
    }

    #[test]
    fn test_duplicate_row_apply() {
        test_logger();
        let conn = setup_db_schema();
        let mut conn_2 = setup_db_schema();
        let user = create_user();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let _chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        let rows = get_delta(&conn, &user.user_id, 0).unwrap();
        assert_eq!(rows.chats.len(), 4);
        let chat_bytes = encode_delta_to_bytes(&rows);
        let decoded_chat = decode_delta_from_bytes(&chat_bytes).unwrap();
        assert!(apply_delta(&mut conn_2, decoded_chat.clone()).is_ok());
        let rows = get_delta(&conn_2, &user.user_id, 0).unwrap();
        assert_eq!(rows.chats.len(), 4);
        assert!(apply_delta(&mut conn_2, decoded_chat).is_ok());
        let rows = get_delta(&conn_2, &user.user_id, 0).unwrap();
        assert_eq!(rows.chats.len(), 4);
    }

    #[test]
    fn test_e2e_syncing_both_ways_w_eventual_consistency() {
        test_logger();
        let mut conn = setup_db_schema();
        let mut conn_2 = setup_db_schema();
        let user_a = create_user_by_id("user_a");
        let user_b = create_user_by_id("user_b");

        create_session(&conn, "session_abc", "sesh", &user_a.user_id).unwrap();
        // Node user A adds stuff
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let _chat_1 =
            save_chat(&conn, &user_a, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user_a, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user_a, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user_a, chat_response.clone()).expect("chat should be saved");

        // Node user B adds stuff
        let input = "4+4";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let _chat_1 =
            save_chat(&conn_2, &user_b, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn_2, &user_b, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn_2, &user_b, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn_2, &user_b, chat_response.clone()).expect("chat should be saved");

        // Node A wants to sync with Node B

        // 1. So its sends last_row_counter of Node B to Node B and hopefully
        //  it sends the diff since then and last_row_counter of Node A back..

        let user_b_last_entry_of_user_a = get_last_row_counter(&conn, &user_b.user_id).unwrap();

        // user_b is extracting the row's of it since the given last_row_counter
        let user_bs_diff_rows =
            get_delta(&conn_2, &user_b.user_id, user_b_last_entry_of_user_a).unwrap();

        assert_eq!(user_bs_diff_rows.chats.len(), 4);

        // user_bs diff is encoded
        let user_b_chat_bytes = encode_delta_to_bytes(&user_bs_diff_rows);

        // send to user_a and its decoded
        let user_b_decoded_chat = decode_delta_from_bytes(&user_b_chat_bytes).unwrap();

        // Now user_a is gonna apply the user_b diff
        assert!(apply_delta(&mut conn, user_b_decoded_chat).is_ok());

        // Just checking if we user_a has all 8 rows

        let user_a_rows = conn
            .query_row("select count(*) from chats", [], |row| {
                row.get::<usize, i64>(0)
            })
            .unwrap();

        assert_eq!(user_a_rows, 8);

        // cool, now lets do the reverse sync, user B syncs user A stuff

        let user_a_last_entry_of_user_b = get_last_row_counter(&conn_2, &user_a.user_id).unwrap();

        // user_a is extracting the row's of it since the given last_row_counter
        let user_as_diff_rows =
            get_delta(&conn, &user_a.user_id, user_a_last_entry_of_user_b).unwrap();

        assert_eq!(user_as_diff_rows.chats.len(), 4);

        // user_as diff is encoded
        let user_a_chat_bytes = encode_delta_to_bytes(&user_as_diff_rows);

        // send to user_b and its decoded
        let user_a_decoded_chat = decode_delta_from_bytes(&user_a_chat_bytes).unwrap();

        // Now user_b is gonna apply the user_b diff
        assert!(apply_delta(&mut conn_2, user_a_decoded_chat).is_ok());

        // Just checking eventual consistency

        let user_a_rows = conn
            .query_row("select count(*) from chats", [], |row| {
                row.get::<usize, i64>(0)
            })
            .unwrap();

        let user_b_rows = conn_2
            .query_row("select count(*) from chats", [], |row| {
                row.get::<usize, i64>(0)
            })
            .unwrap();

        assert_eq!(user_a_rows, user_b_rows);

        let user_b_sessions = conn_2
            .query_row("select count(*) from sessions", [], |row| {
                row.get::<usize, i64>(0)
            })
            .unwrap();

        assert_eq!(user_b_sessions, 1);
    }

    #[test]
    fn test_e2e_syncing_both_ways_w_eventual_consistency_multiple_sessions() {
        test_logger();
        let mut conn = setup_db_schema();
        let mut conn_2 = setup_db_schema();
        let user_a = create_user_by_id("user_a");
        let user_b = create_user_by_id("user_b");

        create_session(&conn, "session_abc", "sesh", &user_a.user_id).unwrap();
        // Node user A adds stuff
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let _chat_1 =
            save_chat(&conn, &user_a, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user_a, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user_a, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user_a, chat_response.clone()).expect("chat should be saved");

        // Node user B adds stuff
        create_session(&conn_2, "session_def", "sesh", &user_b.user_id).unwrap();
        let input = "4+4";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_def"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let _chat_1 =
            save_chat(&conn_2, &user_b, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn_2, &user_b, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn_2, &user_b, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn_2, &user_b, chat_response.clone()).expect("chat should be saved");

        // Node A wants to sync with Node B

        // 1. So its sends last_row_counter of Node B to Node B and hopefully
        //  it sends the diff since then and last_row_counter of Node A back..

        let user_b_last_entry_of_user_a = get_last_row_counter(&conn, &user_b.user_id).unwrap();

        // user_b is extracting the row's of it since the given last_row_counter
        let user_bs_diff_rows =
            get_delta(&conn_2, &user_b.user_id, user_b_last_entry_of_user_a).unwrap();

        assert_eq!(user_bs_diff_rows.chats.len(), 4);

        // user_bs diff is encoded
        let user_b_chat_bytes = encode_delta_to_bytes(&user_bs_diff_rows);

        // send to user_a and its decoded
        let user_b_decoded_chat = decode_delta_from_bytes(&user_b_chat_bytes).unwrap();

        // Now user_a is gonna apply the user_b diff
        assert!(apply_delta(&mut conn, user_b_decoded_chat).is_ok());

        // Just checking if we user_a has all 8 rows

        let user_a_rows = conn
            .query_row("select count(*) from chats", [], |row| {
                row.get::<usize, i64>(0)
            })
            .unwrap();

        assert_eq!(user_a_rows, 8);
        let user_a_sessions = conn
            .query_row("select count(*) from sessions", [], |row| {
                row.get::<usize, i64>(0)
            })
            .unwrap();

        assert_eq!(user_a_sessions, 2);

        // cool, now lets do the reverse sync, user B syncs user A stuff

        let user_a_last_entry_of_user_b = get_last_row_counter(&conn_2, &user_a.user_id).unwrap();

        // user_a is extracting the row's of it since the given last_row_counter
        let user_as_diff_rows =
            get_delta(&conn, &user_a.user_id, user_a_last_entry_of_user_b).unwrap();

        assert_eq!(user_as_diff_rows.chats.len(), 4);

        // user_as diff is encoded
        let user_a_chat_bytes = encode_delta_to_bytes(&user_as_diff_rows);

        // send to user_b and its decoded
        let user_a_decoded_chat = decode_delta_from_bytes(&user_a_chat_bytes).unwrap();

        // Now user_b is gonna apply the user_b diff
        assert!(apply_delta(&mut conn_2, user_a_decoded_chat).is_ok());

        // Just checking eventual consistency

        let user_a_rows = conn
            .query_row("select count(*) from chats", [], |row| {
                row.get::<usize, i64>(0)
            })
            .unwrap();

        let user_b_rows = conn_2
            .query_row("select count(*) from chats", [], |row| {
                row.get::<usize, i64>(0)
            })
            .unwrap();

        assert_eq!(user_a_rows, user_b_rows);

        let user_b_sessions = conn_2
            .query_row("select count(*) from sessions", [], |row| {
                row.get::<usize, i64>(0)
            })
            .unwrap();

        assert_eq!(user_b_sessions, 2);
    }
    #[test]
    fn test_valid_input_create_session() {
        let conn = setup_db_schema();
        let user = create_user();

        let session = create_session(&conn, "id-1", "sesh-1", &user.user_id).unwrap();
        assert_eq!(user.user_id, session.creator_id);
    }

    #[test]
    fn test_duplicate_id_create_session() {
        let conn = setup_db_schema();
        let user = create_user();

        let session = create_session(&conn, "id-1", "sesh-1", &user.user_id).unwrap();
        assert_eq!(user.user_id, session.creator_id);

        let session_2 = create_session(&conn, "id-1", "sesh-1", &user.user_id).unwrap();
        assert_eq!(user.user_id, session_2.creator_id);
    }

    #[test]
    fn test_fetching_models_used_in_session() {
        let conn = setup_db_schema();
        let user = create_user();
        let input = "2+2";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };

        let chat_response_2 = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_abc"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "kimi".to_owned(),
        };
        create_session(&conn, "session_abc", "sesh", &user.user_id).unwrap();
        let _chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response_2.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        conn.execute("insert into chats(id, user_id, content, resp_id, role, context_id, created_at, updated_at, row_counter, session_id, model_name) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)", (Uuid::now_v7().to_string(), &user.user_id, &chat_response.input, None::<String>, Into::<String>::into(chat_response.role),  &chat_response.parent_chat_id, get_unix_time_now().to_string(), get_unix_time_now().to_string(), 1, "session_abc".to_owned(), None::<String>)).unwrap();

        create_session(&conn, "session_def", "sesh-2", &user.user_id).unwrap();

        let input = "4+4";
        let chat_response = ChatResponse {
            input: input.to_owned(),
            session_id: String::from("session_def"),
            role: Role::User,
            parent_chat_id: None,
            model_used: "gpt-oss".to_owned(),
        };
        let _chat_1 = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");
        let _ = save_chat(&conn, &user, chat_response.clone()).expect("chat should be saved");

        let rows = get_delta(&conn, &user.user_id, 0).unwrap();
        assert_eq!(rows.sessions.len(), 2);
        assert_eq!(rows.chats.len(), 7);
        let models = fetch_models_used_by_session(&conn, "session_abc").unwrap();

        assert_eq!(models.len(), 2);
        assert_eq!(models[0], "gpt-oss".to_owned());
        assert_eq!(models[1], "kimi");
    }

    struct SavedChatRow {
        content: String,
        resp_id: Option<String>,
        role: String,
        user_id: String,
        context_id: Option<String>,
    }

    fn fetch_saved_chat_row(conn: &Connection, chat_id: &str) -> SavedChatRow {
        conn.query_row(
            "SELECT content, resp_id, role, user_id, context_id FROM chats WHERE id = ?1",
            [chat_id.to_string()],
            |row| {
                Ok(SavedChatRow {
                    content: row.get(0)?,
                    resp_id: row.get(1)?,
                    role: row.get(2)?,
                    user_id: row.get(3)?,
                    context_id: row.get(4)?,
                })
            },
        )
        .expect("saved chat row should exist")
    }

    fn pi_message(role: Role, content: serde_json::Value) -> super::PiMsgEvent {
        serde_json::from_value(serde_json::json!({
            "role": role,
            "content": content,
            "timestamp": 1,
        }))
        .unwrap()
    }

    fn saved_contents(conn: &Connection, session_id: &str) -> Vec<(Role, String)> {
        super::fetch_chats_by_session_id(conn, session_id)
            .unwrap()
            .chats
            .into_iter()
            .map(|chat| (chat.role, chat.content))
            .collect()
    }

    #[test]
    fn the_first_prompt_creates_the_session_named_after_it() {
        let conn = setup_db_schema();
        let user = create_user();

        super::save_prompt(&conn, &user, "s1", "llama", "capital of India?").unwrap();

        let session = fetch_session(&conn, "s1").unwrap().unwrap();
        assert_eq!(session.name, "capital of India?");
        assert_eq!(
            saved_contents(&conn, "s1"),
            [(Role::User, "capital of India?".to_owned())]
        );
    }

    #[test]
    fn a_reply_is_saved_as_its_text_and_the_whole_turn_goes_in_the_snapshot() {
        let conn = setup_db_schema();
        let user = create_user();
        let turn = super::save_prompt(&conn, &user, "s1", "llama", "what is in /tmp?").unwrap();
        let messages = vec![
            pi_message(
                Role::User,
                serde_json::json!([{ "type": "text", "text": "the chat so far, then: what is in /tmp?" }]),
            ),
            pi_message(
                Role::Assistant,
                serde_json::json!([
                    { "type": "thinking", "thinking": "I should look" },
                    { "type": "text", "text": "Let me look." },
                    { "type": "toolCall", "name": "ls", "arguments": { "path": "/tmp" } },
                ]),
            ),
            pi_message(
                Role::ToolResult,
                serde_json::json!([{ "type": "text", "text": "a.txt" }]),
            ),
            pi_message(
                Role::Assistant,
                serde_json::json!([{ "type": "text", "text": "Only a.txt." }]),
            ),
        ];

        super::save_reply(&conn, &user, turn, messages).unwrap();

        assert_eq!(
            saved_contents(&conn, "s1"),
            [
                (Role::User, "what is in /tmp?".to_owned()),
                (Role::Assistant, "Let me look.\n\nOnly a.txt.".to_owned()),
            ]
        );
        let snapshot = session_snapshot(&conn, "s1").unwrap().unwrap();
        assert_eq!(snapshot.turns.len(), 1);
        let saved = &snapshot.turns[0].messages;
        assert_eq!(saved.len(), 4);
        // typed message only
        assert_eq!(
            saved[0].content[0].text.as_deref(),
            Some("what is in /tmp?")
        );
        assert_eq!(
            saved[1].content[0].thinking.as_deref(),
            Some("I should look")
        );
        assert_eq!(saved[1].content[2].name.as_deref(), Some("ls"));
        assert_eq!(snapshot.turns[0].model, "llama");
    }

    #[test]
    fn a_chat_saved_without_a_snapshot_keeps_its_earlier_turns() {
        let conn = setup_db_schema();
        let user = create_user();
        let earlier = |role, input: &str, parent| ChatResponse {
            input: input.to_owned(),
            session_id: "s1".to_owned(),
            role,
            parent_chat_id: parent,
            model_used: "llama".to_owned(),
        };
        let asked = save_first_chat(&conn, &user, "hi", earlier(Role::User, "hi", None)).unwrap();
        save_chat(
            &conn,
            &user,
            earlier(Role::Assistant, "hello", Some(asked.id)),
        )
        .unwrap();

        let turn = super::save_prompt(&conn, &user, "s1", "llama", "and you?").unwrap();
        let reply = pi_message(
            Role::Assistant,
            serde_json::json!([{ "type": "text", "text": "fine" }]),
        );
        super::save_reply(&conn, &user, turn, vec![reply]).unwrap();

        let snapshot = session_snapshot(&conn, "s1").unwrap().unwrap();
        let texts: Vec<Vec<Option<&str>>> = snapshot
            .turns
            .iter()
            .map(|turn| {
                turn.messages
                    .iter()
                    .map(|msg| msg.content[0].text.as_deref())
                    .collect()
            })
            .collect();
        assert_eq!(texts, [vec![Some("hi"), Some("hello")], vec![Some("fine")]]);
    }

    #[test]
    fn a_reply_without_text_is_kept_in_the_snapshot_only() {
        let conn = setup_db_schema();
        let user = create_user();
        let turn = super::save_prompt(&conn, &user, "s1", "llama", "think").unwrap();
        let stopped = pi_message(
            Role::Assistant,
            serde_json::json!([{ "type": "thinking", "thinking": "hmm" }]),
        );

        super::save_reply(&conn, &user, turn, vec![stopped]).unwrap();

        assert_eq!(
            saved_contents(&conn, "s1"),
            [(Role::User, "think".to_owned())]
        );
        let snapshot = session_snapshot(&conn, "s1").unwrap().unwrap();
        assert_eq!(snapshot.turns[0].messages.len(), 1);
    }

    #[test]
    fn a_message_an_older_client_also_saves_is_kept_once() {
        let conn = setup_db_schema();
        let user = create_user();
        let from_client = |role, input: &str| ChatResponse {
            input: input.to_owned(),
            session_id: "s1".to_owned(),
            role,
            parent_chat_id: None,
            model_used: "llama".to_owned(),
        };
        // client saves the message before the daemon and the reply after
        save_first_chat(&conn, &user, "hi", from_client(Role::User, "hi")).unwrap();
        let turn = super::save_prompt(&conn, &user, "s1", "llama", "hi").unwrap();
        let reply = pi_message(
            Role::Assistant,
            serde_json::json!([{ "type": "text", "text": "hello" }]),
        );
        super::save_reply(&conn, &user, turn, vec![reply]).unwrap();
        super::save_chat_once(&conn, &user, from_client(Role::Assistant, "hello")).unwrap();

        assert_eq!(
            saved_contents(&conn, "s1"),
            [
                (Role::User, "hi".to_owned()),
                (Role::Assistant, "hello".to_owned())
            ]
        );
        let snapshot = session_snapshot(&conn, "s1").unwrap().unwrap();
        assert_eq!(snapshot.turns.len(), 1);
    }

    #[test]
    fn a_reply_an_older_client_saves_first_is_kept_once() {
        let conn = setup_db_schema();
        let user = create_user();
        let turn = super::save_prompt(&conn, &user, "s1", "llama", "hi").unwrap();
        let from_client = ChatResponse {
            input: "hello".to_owned(),
            session_id: "s1".to_owned(),
            role: Role::Assistant,
            parent_chat_id: None,
            model_used: "llama".to_owned(),
        };
        // client saves the reply before the daemon runs save_reply
        super::save_chat_once(&conn, &user, from_client).unwrap();
        let reply = pi_message(
            Role::Assistant,
            serde_json::json!([{ "type": "text", "text": "hello" }]),
        );
        super::save_reply(&conn, &user, turn, vec![reply]).unwrap();

        assert_eq!(
            saved_contents(&conn, "s1"),
            [
                (Role::User, "hi".to_owned()),
                (Role::Assistant, "hello".to_owned())
            ]
        );
        let snapshot = session_snapshot(&conn, "s1").unwrap().unwrap();
        assert_eq!(snapshot.turns.len(), 1);
    }

    #[test]
    fn the_same_message_after_a_reply_is_a_new_message() {
        let conn = setup_db_schema();
        let user = create_user();
        for _ in 0..2 {
            let turn = super::save_prompt(&conn, &user, "s1", "llama", "again").unwrap();
            let reply = pi_message(
                Role::Assistant,
                serde_json::json!([{ "type": "text", "text": "ok" }]),
            );
            super::save_reply(&conn, &user, turn, vec![reply]).unwrap();
        }

        assert_eq!(saved_contents(&conn, "s1").len(), 4);
    }

    pub fn create_user() -> User {
        User {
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
        }
    }
    fn create_user_by_id(user_id: &str) -> User {
        User {
            id: Uuid::now_v7().to_string(),
            user_id: String::from(user_id),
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
        }
    }
    pub fn setup_db_schema() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS chats (
        id TEXT PRIMARY KEY,
        content TEXT NOT NULL,
        resp_id TEXT,
        role TEXT NOT NULL,
        user_id TEXT NOT NULL,
        context_id TEXT ,
        created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
        updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
        row_counter INTEGER,
        session_id TEXT,
        model_name TEXT
    );",
            [],
        )
        .unwrap();

        conn.execute(
            "CREATE TABLE IF NOT EXISTS sessions (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            creator_id TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            snapshot TEXT
        )",
            [],
        )
        .unwrap();

        conn.execute(
            "CREATE INDEX idx_chats_session_id ON chats(session_id);",
            [],
        )
        .unwrap();
        conn
    }
}
