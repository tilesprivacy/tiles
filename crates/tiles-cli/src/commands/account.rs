//! `tiles account`

use anyhow::Result;
use owo_colors::OwoColorize;

use crate::api::{CreateAccountOutcome, DaemonApi, LocalAccount};

/// `tiles account`: shows the local root identity, or how to create one
pub async fn show_account(api: &DaemonApi) -> Result<()> {
    println!(
        "{}",
        account_status_output(api.fetch_local_account().await?.as_ref())
    );
    Ok(())
}

/// `tiles account create [NICKNAME]`: creates a local root identity through the daemon
pub async fn create_account(api: &DaemonApi, nickname: Option<&str>) -> Result<()> {
    let outcome = api.create_local_account(nickname).await?;
    println!("{}", create_account_line(&outcome));
    Ok(())
}

/// `tiles account set-nickname <NICKNAME>`: updates the local root account's nickname
pub async fn set_account_nickname(api: &DaemonApi, nickname: &str) -> Result<()> {
    match api.set_local_account_nickname(nickname).await? {
        Some(account) => println!(
            "Nickname {} has been set for ID: {}",
            account.nickname, account.id
        ),
        None => println!("{}", account_not_created_message()),
    }
    Ok(())
}

fn account_status_output(account: Option<&LocalAccount>) -> String {
    match account {
        Some(account) => format!("id: {}\nnickname: {}\n", account.id, account.nickname),
        None => account_not_created_message(),
    }
}

fn create_account_line(outcome: &CreateAccountOutcome) -> String {
    match outcome {
        CreateAccountOutcome::Created(account) => {
            format!("Local Identity has been created with id: {}", account.id)
        }
        CreateAccountOutcome::AlreadyExists(reason) => reason.clone(),
    }
}

fn account_not_created_message() -> String {
    format!(
        "Local Identity not created yet, use {}",
        "tiles account create".yellow()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_status_formats_identity_or_missing_hint() {
        let account = LocalAccount {
            id: "did:key:root".to_owned(),
            nickname: "alice".to_owned(),
        };
        assert_eq!(
            account_status_output(Some(&account)),
            "id: did:key:root\nnickname: alice\n"
        );
        assert!(account_status_output(None).contains("tiles account create"));
    }

    #[test]
    fn create_account_line_handles_created_and_existing_outcomes() {
        let created = CreateAccountOutcome::Created(LocalAccount {
            id: "did:key:root".to_owned(),
            nickname: "alice".to_owned(),
        });
        assert_eq!(
            create_account_line(&created),
            "Local Identity has been created with id: did:key:root"
        );

        let existing = CreateAccountOutcome::AlreadyExists(
            "Local Identity exists with id: did:key:root".to_owned(),
        );
        assert_eq!(
            create_account_line(&existing),
            "Local Identity exists with id: did:key:root"
        );
    }
}
