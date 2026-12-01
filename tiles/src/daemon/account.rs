//! APIs for user account related management

use crate::{
    core::{
        account::local::{
            RootUser, create_root_account, get_root_user_details, get_user,
            save_root_account_with_provider, set_nickname, update_user,
        },
        init_account,
        storage::db::{DBTYPE, Dbconn, get_db_conn},
    },
    daemon::{ApiJson, ApiResponse, AppError, AppState, authz::UpdatePeerParams},
    utils::config::{ConfigProvider, DefaultProvider, get_or_create_config},
};
use axum::{
    Router,
    response::IntoResponse,
    routing::{get, post},
};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
struct CreateAccount {
    #[serde(default)]
    nickname: Option<String>,
}

#[derive(Deserialize)]
struct SetNickname {
    nickname: String,
}

/// Routers for account apis
///
/// These are to be merged with the main router in daemon/mod.rs
pub fn account_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v1/tilekit/account/status", get(status))
        .route("/v1/tilekit/account/create", post(create_account))
        .route(
            "/v1/tilekit/account/set-nickname",
            post(set_account_nickname),
        )
}

async fn status() -> Result<impl IntoResponse, AppError> {
    get_account_status(DefaultProvider)
}

fn get_account_status(provider: impl ConfigProvider) -> Result<impl IntoResponse, AppError> {
    let config =
        get_or_create_config(provider).map_err(|e| AppError::InternalServerError(e.to_string()))?;
    let root_user_details =
        get_root_user_details(&config).map_err(|e| AppError::InternalServerError(e.to_string()))?;

    if root_user_details.id.is_empty() {
        Err(AppError::NotFound(
            "Not local account found, please create one".to_string(),
        ))
    } else {
        Ok(ApiResponse::success(root_user_details))
    }
}

async fn create_account(
    ApiJson(payload): ApiJson<CreateAccount>,
) -> Result<impl IntoResponse, AppError> {
    let created = do_create_account(DefaultProvider, payload).await;

    // an earlier attempt can have saved the config and failed on the database,
    // so an existing account gets its row too
    if matches!(created, Ok(_) | Err(AppError::AlreadyExists(_))) {
        save_account_to_db()?;
    }

    created
}

// saved chats are owned by the database copy of the account, which only the
// cli used to write.
fn save_account_to_db() -> Result<(), AppError> {
    let db_conn = Dbconn {
        chat: get_db_conn(&DBTYPE::CHAT)
            .map_err(|e| AppError::InternalServerError(e.to_string()))?,
        common: get_db_conn(&DBTYPE::COMMON)
            .map_err(|e| AppError::InternalServerError(e.to_string()))?,
    };
    init_account(&db_conn).map_err(|e| AppError::InternalServerError(e.to_string()))
}

async fn do_create_account(
    provider: impl ConfigProvider + Clone,
    payload: CreateAccount,
) -> Result<impl IntoResponse, AppError> {
    let config = get_or_create_config(provider.clone())
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;

    let root_user_details =
        get_root_user_details(&config).map_err(|e| AppError::InternalServerError(e.to_string()))?;

    if !root_user_details.id.is_empty() {
        let err_msg = format!("Local Identity exists with id: {}", root_user_details.id);
        Err(AppError::AlreadyExists(err_msg))
    } else {
        let root_user_config = RootUser::new(
            &create_root_account(&config, payload.nickname)
                .await
                .map_err(|e| AppError::InternalServerError(e.to_string()))?,
        )
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;

        save_root_account_with_provider(config, &root_user_config.to_table(), provider)
            .map_err(|e| AppError::InternalServerError(e.to_string()))?;
        Ok(ApiResponse::success(root_user_config))
    }
}

async fn set_account_nickname(
    ApiJson(payload): ApiJson<SetNickname>,
) -> Result<impl IntoResponse, AppError> {
    let updated = do_set_nickname(DefaultProvider, &payload.nickname)?;
    sync_nickname_to_db(&updated)?;
    Ok(ApiResponse::success(updated))
}

fn do_set_nickname(
    provider: impl ConfigProvider + Clone,
    nickname: &str,
) -> Result<RootUser, AppError> {
    let nickname = nickname.trim();
    if nickname.is_empty() {
        return Err(AppError::BadRequest("Nickname cannot be empty".to_owned()));
    }

    let config = get_or_create_config(provider.clone())
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;
    let root_user_details =
        get_root_user_details(&config).map_err(|e| AppError::InternalServerError(e.to_string()))?;

    if root_user_details.id.is_empty() {
        return Err(AppError::NotFound(
            "Not local account found, please create one".to_owned(),
        ));
    }

    let updated_table = set_nickname(&config, nickname)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;
    let updated_user =
        RootUser::new(&updated_table).map_err(|e| AppError::InternalServerError(e.to_string()))?;
    save_root_account_with_provider(config, &updated_table, provider)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;

    Ok(updated_user)
}

fn sync_nickname_to_db(root_user: &RootUser) -> Result<(), AppError> {
    let common_db =
        get_db_conn(&DBTYPE::COMMON).map_err(|e| AppError::InternalServerError(e.to_string()))?;
    if get_user(&common_db, &root_user.id)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?
        .is_some()
    {
        update_user(
            &common_db,
            UpdatePeerParams {
                user_did: root_user.id.clone(),
                username: Some(root_user.nickname.clone()),
            },
        )
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;
    } else {
        save_account_to_db()?;
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {

    use crate::{
        daemon::account::{CreateAccount, do_create_account, do_set_nickname, get_account_status},
        utils::config::{ConfigProvider, get_or_create_config},
    };
    use anyhow::Result;
    use axum::response::IntoResponse;
    use http_body_util::BodyExt;
    use reqwest::StatusCode;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[derive(Debug, Clone)]
    pub struct MockProvider {
        pub tmp_path: PathBuf,
    }

    impl ConfigProvider for MockProvider {
        fn get_config_dir(&self) -> Result<PathBuf> {
            Ok(self.tmp_path.clone())
        }
        fn get_or_create_config_dir(&self) -> Result<PathBuf> {
            Ok(self.tmp_path.clone())
        }
        fn get_data_dir(&self) -> Result<PathBuf> {
            Ok(self.tmp_path.clone())
        }
        fn get_or_create_data_dir(&self) -> Result<PathBuf> {
            Ok(self.tmp_path.clone())
        }
        fn get_user_data_dir(&self) -> Result<PathBuf> {
            Ok(self.tmp_path.clone())
        }
        fn get_lib_dir(&self) -> Result<PathBuf> {
            Ok(self.tmp_path.clone())
        }
        fn get_user_bin_dir(&self) -> Result<PathBuf> {
            Ok(self.tmp_path.clone())
        }
        fn get_user_bin_path(&self) -> Result<PathBuf> {
            Ok(self.tmp_path.clone())
        }
    }
    fn use_sample_keyring_store() -> Result<()> {
        keyring_core::set_default_store(keyring_core::sample::Store::new()?);
        Ok(())
    }
    #[test]
    fn test_account_status() {
        let res = get_account_status(MockProvider {
            tmp_path: tempdir().unwrap().path().to_path_buf(),
        });

        assert!(res.is_err());

        if let Err(err) = res {
            let response = err.into_response();
            assert_eq!(response.status(), StatusCode::NOT_FOUND)
        }
    }
    #[tokio::test]
    async fn test_create_account() {
        use_sample_keyring_store().unwrap();
        let tmp_dir = tempdir().unwrap();
        let mock_provider = MockProvider {
            tmp_path: tmp_dir.path().to_path_buf(),
        };

        let res = do_create_account(
            mock_provider.clone(),
            CreateAccount {
                nickname: Some("madclaws".to_owned()),
            },
        )
        .await;

        assert!(res.is_ok());

        let response = res.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap();
        let b_bytes = body.to_bytes();
        assert!(
            String::from_utf8(b_bytes.to_vec())
                .unwrap()
                .contains("madclaws")
        );

        let updated = do_set_nickname(mock_provider.clone(), "new-nick").unwrap();
        assert_eq!(updated.nickname, "new-nick");
        let saved_config = get_or_create_config(mock_provider).unwrap();
        assert_eq!(
            saved_config["root-user"]["nickname"].as_str(),
            Some("new-nick")
        );
    }

    #[test]
    fn test_set_nickname_errors_when_missing_account_or_empty() {
        let tmp_dir = tempdir().unwrap();
        let mock_provider = MockProvider {
            tmp_path: tmp_dir.path().to_path_buf(),
        };

        let missing = do_set_nickname(mock_provider.clone(), "alice").unwrap_err();
        assert_eq!(missing.into_response().status(), StatusCode::NOT_FOUND);

        let empty = do_set_nickname(mock_provider, "   ").unwrap_err();
        assert_eq!(empty.into_response().status(), StatusCode::BAD_REQUEST);
    }
}
