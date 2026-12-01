//! First-time user experience (FTUE) onboarding and startup banner

use std::io::{self, BufRead, Write};

use anyhow::{Result, anyhow};
use owo_colors::OwoColorize;

use crate::api::{CreateAccountOutcome, DaemonApi, LocalAccount};
use crate::commands::data::resolve_data_path;

const FTUE_VERSION_TITLE: &str = "Tiles";
const PRODUCT_DESCRIPTION: &str = "A local-first, collaborative AI assistant that works for you. Built with open models and decentralized protocols";
const FTUE_HEADER: &str = "Initializing local account...";
const FTUE_ASCII_ART: &str = r#"
                               .:-::.
                       .:-+*#%@@@@@@%#**+=
               .:-=*#%@@@@@%%#***#%%@@@%=.
       .:-=+#%@@@@@%%##****#%@@@@@@@%*=
   -#%@@@@@@%#*****#%%@@@@@@%#*=-:.
 -#@%%#####%%%%@@@%%#@@@@@#.
-###%@@@@@@@@@%%%%%%@@@@@*
  ..:--=+##*+==@@@@@@@@@=
             .#@@@@@@@@:
            -@@@@@@@@#.
           +@@@@@%@@*
          #@@@@#+@@=
        .%@@@@#+@@:
       .@@@@@##@#.
        %@@@#%@*
        :@@*@@=
         -+@@:
          .-.
"#;

const FTUE_REASSURANCE_LOCAL: &str = "A local-first, collaborative AI assistant that works for you. Built with open models and decentralized protocols";
const FTUE_NICKNAME_PROMPT: &str = "Choose a username:";
const FTUE_NICKNAME_REQUIRED: &str = "Username is required. Please enter a username:";
const FTUE_ACCOUNT_CREATED: &str = "✓ Account created";
const FTUE_ACCOUNT_LABEL: &str = "Account";
const FTUE_ACCOUNT_DETAILS_HINT: &str = "View full details:";
const FTUE_ACCOUNT_DETAILS_COMMAND: &str = "tiles account";
const FTUE_DATA_DIR_PROMPT: &str = "Data directory";
const FTUE_DATA_DIR_CHANGE_HINT: &str = "Change data folder later:";
const FTUE_DATA_DIR_CHANGE_COMMAND: &str = "tiles data set-path <PATH>";
const FTUE_CUSTOM_DATA_PROMPT: &str = "Use a custom data folder now? [y/N]";

/// Prints the Tiles ASCII banner and version immediately on startup
pub fn print_banner(version: &str) {
    let mut output = io::stdout();
    let _ = write_banner(version, &mut output);
}

fn write_banner(version: &str, output: &mut impl Write) -> io::Result<()> {
    writeln!(output, "{}", FTUE_ASCII_ART.blue())?;
    writeln!(output, "{FTUE_VERSION_TITLE} {version}")?;
    writeln!(output)
}

/// Runs first-time onboarding (or prints the returning-user runtime context) through the daemon
pub async fn run_ftue(api: &DaemonApi) -> Result<()> {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut output = io::stdout();
    run_ftue_with_io(api, &mut input, &mut output).await
}

async fn run_ftue_with_io(
    api: &DaemonApi,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<()> {
    let account = api.fetch_local_account().await?;
    let data_dir = api.fetch_data_path().await?;

    match account {
        None => {
            writeln!(output, "{FTUE_HEADER}")?;
            writeln!(output)?;
            writeln!(output, "{FTUE_REASSURANCE_LOCAL}")?;
            writeln!(output)?;
            setup_root_account(api, input, output).await?;
            setup_default_user_data_dir(api, &data_dir, input, output).await?;
        }
        Some(account) => {
            writeln!(output, "{PRODUCT_DESCRIPTION}")?;
            writeln!(output)?;
            print_runtime_context(&data_dir, &account, output)?;
        }
    }

    Ok(())
}

fn print_runtime_context(
    directory: &str,
    account: &LocalAccount,
    output: &mut impl Write,
) -> Result<()> {
    let nickname = if account.nickname.is_empty() {
        "Unknown"
    } else {
        account.nickname.as_str()
    };

    writeln!(output, "Account:")?;
    writeln!(output, "  {nickname} (DID: {})", account.id)?;
    writeln!(output, "Directory:")?;
    writeln!(output, "  {directory}")?;
    writeln!(output)?;
    Ok(())
}

async fn setup_root_account(
    api: &DaemonApi,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<()> {
    writeln!(output, "{FTUE_NICKNAME_PROMPT}")?;
    let nickname = read_required_nickname(input, output)?;
    let account = match api.create_local_account(Some(&nickname)).await? {
        CreateAccountOutcome::Created(account) => account,
        CreateAccountOutcome::AlreadyExists(reason) => api
            .fetch_local_account()
            .await?
            .ok_or_else(|| anyhow!("{reason}"))?,
    };

    writeln!(output)?;
    writeln!(output, "{FTUE_ACCOUNT_CREATED}")?;
    writeln!(output)?;
    writeln!(output, "{FTUE_ACCOUNT_LABEL}")?;
    writeln!(output, "  Nickname: {}", account.nickname)?;
    writeln!(output, "  DID: {}", account.id)?;
    writeln!(output, "{FTUE_ACCOUNT_DETAILS_HINT}")?;
    writeln!(
        output,
        "  {}",
        FTUE_ACCOUNT_DETAILS_COMMAND.bright_blue().bold()
    )?;
    writeln!(output)?;
    Ok(())
}

async fn setup_default_user_data_dir(
    api: &DaemonApi,
    default_data_dir: &str,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<()> {
    writeln!(output, "{FTUE_DATA_DIR_PROMPT}")?;
    writeln!(output, "  {default_data_dir}")?;
    writeln!(output)?;
    writeln!(output, "{FTUE_DATA_DIR_CHANGE_HINT}")?;
    writeln!(
        output,
        "  {}",
        FTUE_DATA_DIR_CHANGE_COMMAND.bright_blue().bold()
    )?;
    writeln!(output)?;
    writeln!(output, "{FTUE_CUSTOM_DATA_PROMPT}")?;

    let mut line = String::new();
    loop {
        line.clear();
        let bytes = input.read_line(&mut line)?;
        if bytes == 0 {
            return Err(anyhow!(
                "Unexpected end of input while configuring data directory"
            ));
        }
        let choice = line.trim().to_lowercase();

        if choice.is_empty() || choice == "n" {
            match api.set_data_path(default_data_dir).await {
                Ok(_msg) => return Ok(()),
                Err(err) => {
                    let error_msg = format!("Error setting user data path due to {err:?}");
                    writeln!(output, "{}", error_msg.red())?;
                    return Err(anyhow!("Error setting default user data path"));
                }
            }
        }

        if choice == "y" {
            writeln!(output, "Enter custom data path:")?;
            line.clear();
            let bytes = input.read_line(&mut line)?;
            if bytes == 0 {
                return Err(anyhow!(
                    "Unexpected end of input while reading custom data path"
                ));
            }
            let custom_path = line.trim();
            if custom_path.is_empty() {
                writeln!(output, "{}", "Path is required. Try again.".red())?;
                continue;
            }

            let resolved = match resolve_data_path(custom_path) {
                Ok(path) => path,
                Err(err) => {
                    let error_msg = format!("Try again, error setting user data path: {err:?}");
                    writeln!(output, "{}", error_msg.red())?;
                    continue;
                }
            };

            match api.set_data_path(&resolved).await {
                Ok(msg) => {
                    writeln!(output, "{}", msg.green())?;
                    return Ok(());
                }
                Err(err) => {
                    let error_msg = format!("Try again, error setting user data path: {err:?}");
                    writeln!(output, "{}", error_msg.red())?;
                    continue;
                }
            }
        }

        writeln!(
            output,
            "{}",
            "Please enter y or n (or press Enter for default N).".red()
        )?;
    }
}

fn read_required_nickname(input: &mut impl BufRead, output: &mut impl Write) -> Result<String> {
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = input.read_line(&mut line)?;
        if bytes == 0 {
            return Err(anyhow!("Unexpected end of input while reading username"));
        }
        let nickname = line.trim();
        if nickname.is_empty() {
            writeln!(output, "{FTUE_NICKNAME_REQUIRED}")?;
            continue;
        }
        return Ok(nickname.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use reqwest::Client;
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_json, method, path},
    };

    use super::*;

    #[test]
    fn ftue_copy_matches_expected_constants() {
        assert_eq!(
            PRODUCT_DESCRIPTION,
            "A local-first, collaborative AI assistant that works for you. Built with open models and decentralized protocols"
        );
        assert_eq!(FTUE_HEADER, "Initializing local account...");
        assert_eq!(
            FTUE_REASSURANCE_LOCAL,
            "A local-first, collaborative AI assistant that works for you. Built with open models and decentralized protocols"
        );
        assert_eq!(FTUE_NICKNAME_PROMPT, "Choose a username:");
        assert_eq!(FTUE_ACCOUNT_LABEL, "Account");
        assert_eq!(FTUE_ACCOUNT_DETAILS_HINT, "View full details:");
        assert_eq!(FTUE_DATA_DIR_PROMPT, "Data directory");
        assert_eq!(FTUE_DATA_DIR_CHANGE_HINT, "Change data folder later:");
        assert_eq!(
            FTUE_CUSTOM_DATA_PROMPT,
            "Use a custom data folder now? [y/N]"
        );
        assert_eq!(
            FTUE_NICKNAME_REQUIRED,
            "Username is required. Please enter a username:"
        );
    }

    #[test]
    fn banner_prints_ascii_art_and_version() {
        let mut output = Vec::new();
        write_banner("0.5.3", &mut output).unwrap();
        let rendered = String::from_utf8(output).unwrap();
        assert!(rendered.contains("Tiles 0.5.3"));
    }

    #[tokio::test]
    async fn returning_user_prints_account_and_directory() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/tilekit/account/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "id": "did:key:root", "nickname": "alice" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/tilekit/config/data/path"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "path": "/tmp/tiles-data" }
            })))
            .mount(&server)
            .await;

        let api = DaemonApi::new(Client::new(), server.uri());
        let mut input = Cursor::new(b"" as &[u8]);
        let mut output = Vec::new();

        run_ftue_with_io(&api, &mut input, &mut output)
            .await
            .unwrap();

        let rendered = String::from_utf8(output).unwrap();
        assert!(rendered.contains(PRODUCT_DESCRIPTION));
        assert!(rendered.contains("alice (DID: did:key:root)"));
        assert!(rendered.contains("/tmp/tiles-data"));
    }

    #[tokio::test]
    async fn first_run_creates_account_and_accepts_default_data_path() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/tilekit/account/status"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "status": "failed",
                "reason": "Not local account found, please create one"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/tilekit/config/data/path"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "path": "/tmp/default-tiles" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/account/create"))
            .and(body_json(json!({ "nickname": "alice" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "id": "did:key:new", "nickname": "alice" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/config/data/set-path"))
            .and(body_json(json!({ "path": "/tmp/default-tiles" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "path": "/tmp/default-tiles", "message": "Memory path set successfully" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = DaemonApi::new(Client::new(), server.uri());
        // blank username retries, then accepts "alice", then presses Enter for default folder
        let mut input = Cursor::new(b"\nalice\n\n" as &[u8]);
        let mut output = Vec::new();

        run_ftue_with_io(&api, &mut input, &mut output)
            .await
            .unwrap();

        let rendered = String::from_utf8(output).unwrap();
        assert!(rendered.contains(FTUE_NICKNAME_REQUIRED));
        assert!(rendered.contains("Nickname: alice"));
        assert!(rendered.contains("DID: did:key:new"));
    }

    #[tokio::test]
    async fn first_run_allows_custom_data_path() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/tilekit/account/status"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "status": "failed",
                "reason": "Not local account found"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/tilekit/config/data/path"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "path": "/tmp/default-tiles" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/account/create"))
            .and(body_json(json!({ "nickname": "bob" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "id": "did:key:bob", "nickname": "bob" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let expected_path = resolve_data_path(".").unwrap();
        let expected_msg = format!("Memory path set successfully at {expected_path}");
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/config/data/set-path"))
            .and(body_json(json!({ "path": expected_path })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "path": expected_path, "message": expected_msg }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = DaemonApi::new(Client::new(), server.uri());
        let mut input = Cursor::new(b"bob\ny\n.\n" as &[u8]);
        let mut output = Vec::new();

        run_ftue_with_io(&api, &mut input, &mut output)
            .await
            .unwrap();

        let rendered = String::from_utf8(output).unwrap();
        assert!(rendered.contains(&expected_msg));
    }
}
