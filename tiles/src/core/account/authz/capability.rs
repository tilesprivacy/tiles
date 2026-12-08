//! Includes primitives related to capabilities of a token

use std::fmt::Display;

use dialog_ucan::delegation::policy::predicate::Predicate;
use serde::{Deserialize, Serialize};

use crate::core::account::authz::token::TokenType;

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
    pub session_ids: Option<Vec<String>>,
    pub command: SyncCapsCommand,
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

/// Infer rules needed for token generation from the passed capability
pub fn generate_commands_and_predicates(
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
