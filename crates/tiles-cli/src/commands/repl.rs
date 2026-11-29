//! What the slash commands do and print

use std::env;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Result, bail};
use owo_colors::OwoColorize;

use crate::api::{
    AtprotoAccount, DaemonApi, PromptEvent, Session, SessionChats, ShareOutcome, ShareVisibility,
    Skill,
};
use crate::atproto::sign_in;

/// A saved session loaded from the daemon for `/resume`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSession {
    pub id: String,
    pub name: String,
    pub snapshot: Option<String>,
    pub history: String,
    pub last_chat_id: Option<String>,
}

/// `/sessions`: prints the saved sessions, newest first
pub async fn show_session_list(api: &DaemonApi) -> Result<()> {
    for line in session_list_lines(&api.fetch_sessions().await?) {
        println!("{line}");
    }
    Ok(())
}

fn session_list_lines(sessions: &[Session]) -> Vec<String> {
    sessions
        .iter()
        .enumerate()
        .map(|(index, session)| format!("{}.\t{}\t{}", index + 1, session.id, session.name))
        .collect()
}

/// `/share`: asks how to share the chat, and offers a sign in when it needs one
pub async fn share_session_command(api: &DaemonApi, session_id: &str) -> Result<()> {
    let visibility = ask_share_visibility()?;

    let mut outcome = api.share_session(session_id, visibility).await?;
    if outcome == ShareOutcome::NotSignedIn {
        if !sign_in_to_share(api).await? {
            return Ok(());
        }
        outcome = api.share_session(session_id, visibility).await?;
    }
    println!("{}", share_outcome_line(&outcome));
    Ok(())
}

// enter takes the default the prompt shows
fn ask_share_visibility() -> Result<ShareVisibility> {
    loop {
        println!(
            "{}",
            "Do you want to share as a private session? (Y/n)".yellow()
        );
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        match answer.trim() {
            "" | "y" | "Y" => return Ok(ShareVisibility::Private),
            "n" | "N" => return Ok(ShareVisibility::Public),
            _ => println!("Please answer y or n"),
        }
    }
}

// false when the user says no or the sign in fails
async fn sign_in_to_share(api: &DaemonApi) -> Result<bool> {
    println!("{}", "Sharing a chat session requires logging in, as the data is stored on your ATmosphere PDS.\nDo you want to proceed with the login flow? (Y/n)".yellow());
    if read_answer()? != "y" {
        return Ok(false);
    }

    println!("Please enter your ATmosphere handle (ex: john.bsky.team)");
    let mut handle = String::new();
    io::stdin().read_line(&mut handle)?;
    // bad handle is reported, it does not end the session
    match sign_in(api, handle.trim()).await {
        Ok(_) => Ok(true),
        Err(err) => {
            eprintln!("Could not sign in: {err}");
            Ok(false)
        }
    }
}

fn read_answer() -> Result<String> {
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().to_lowercase())
}

fn share_outcome_line(outcome: &ShareOutcome) -> String {
    match outcome {
        ShareOutcome::Shared { url } => format!("successfully posted at {url}"),
        ShareOutcome::NoSuchSession => "Session doesn't exist or not started yet".to_owned(),
        ShareOutcome::NotSignedIn => {
            "Sign in to an ATmosphere account to share, the chat is stored there".to_owned()
        }
    }
}

/// `/status`: prints the session, model, reasoning level, working directory and ATmosphere
/// sign in. `session` is `None` until the first message is saved
pub async fn show_status(
    api: &DaemonApi,
    session: Option<&Session>,
    model: &str,
    reasoning: &str,
) -> Result<()> {
    let cwd = env::current_dir()?;
    let signed_in = api.fetch_signed_in_account().await?;

    println!("\n");
    for line in status_lines(&cwd, session, model, reasoning, signed_in.as_ref()) {
        println!("{line}");
    }
    Ok(())
}

fn status_lines(
    cwd: &Path,
    session: Option<&Session>,
    model: &str,
    reasoning: &str,
    signed_in: Option<&AtprotoAccount>,
) -> Vec<String> {
    let session_status = match session {
        Some(session) => format!("{} ({})", session.name.yellow(), session.id.dimmed()),
        None => "Session not started yet".to_owned(),
    };
    let atproto_status = match signed_in {
        Some(account) => format!(
            "{}{} ({})",
            "@".blue(),
            account.handle.blue(),
            account.did.dimmed()
        ),
        None => "Not logged-in".to_owned(),
    };
    let statuses = [
        ("Session", session_status),
        ("Model", model.to_owned()),
        ("Reasoning", reasoning.to_owned()),
        ("Working Directory", cwd.display().to_string()),
        ("ATProto", atproto_status),
    ];

    let label_width = statuses
        .iter()
        .map(|(label, _)| label.len())
        .max()
        .unwrap_or(0);
    statuses
        .into_iter()
        .map(|(label, status)| {
            let padding = " ".repeat(label_width - label.len());
            format!("{label}:{padding}\t{status}")
        })
        .collect()
}

/// `/resume <sessionId>`: fetches a saved session through the daemon, prints its messages,
/// and returns the loaded session state
pub async fn load_session_history(api: &DaemonApi, args: &[&str]) -> Result<LoadedSession> {
    let session_id = parse_resume_session_id(args)?;
    let Some(delta) = api.fetch_session_chats(session_id).await? else {
        bail!("Session {session_id} not available");
    };
    for chat in &delta.chats {
        println!("{}", chat.content);
    }
    loaded_session_from_chats(session_id, delta)
}

fn parse_resume_session_id<'a>(args: &[&'a str]) -> Result<&'a str> {
    let Some((_cmd, rest)) = args.split_first() else {
        bail!("Not a valid command");
    };
    match rest.first().copied().filter(|id| !id.trim().is_empty()) {
        Some(id) => Ok(id),
        None => bail!("Please provide sessionId"),
    }
}

fn loaded_session_from_chats(session_id: &str, delta: SessionChats) -> Result<LoadedSession> {
    let Some(saved) = delta.sessions.into_iter().next() else {
        bail!("Session {session_id} not available");
    };
    let last_chat_id = delta.chats.last().map(|chat| chat.id.clone());
    let history = delta
        .chats
        .into_iter()
        .map(|chat| chat.content)
        .collect::<String>();
    Ok(LoadedSession {
        id: saved.id,
        name: saved.name,
        snapshot: saved.snapshot,
        history,
        last_chat_id,
    })
}

/// `/resume <sessionId>` through the daemon: prints the saved history and resumes the
/// session on the daemon's running agent
pub async fn resume_daemon_session(
    api: &DaemonApi,
    args: &[&str],
    modelfile: Option<&str>,
) -> Result<LoadedSession> {
    let loaded = load_session_history(api, args).await?;
    api.resume_session(&loaded.id, modelfile).await?;
    Ok(loaded)
}

/// `/reasoning <level>`: updates the daemon agent's thinking level and returns the active level
pub async fn set_reasoning_command(api: &DaemonApi, args: &[&str]) -> Result<String> {
    let requested = parse_reasoning_level(args)?;
    let actual = api.set_thinking_level(requested).await?;
    println!("{}", reasoning_outcome_line(&actual));
    Ok(actual)
}

fn parse_reasoning_level(args: &[&str]) -> Result<&'static str> {
    let Some((_cmd, rest)) = args.split_first() else {
        bail!("Not a valid command");
    };
    let Some(level) = rest.first().copied().filter(|s| !s.trim().is_empty()) else {
        bail!("Please provide Reasoning effort (low, medium, high)");
    };
    match level.to_lowercase().as_str() {
        "low" => Ok("low"),
        "medium" => Ok("medium"),
        "high" => Ok("high"),
        _ => bail!("Invalid Reasoning value, use /help"),
    }
}

fn reasoning_outcome_line(level: &str) -> String {
    match level {
        "low" | "medium" | "high" => "Reasoning settings updated successfully".to_owned(),
        other => format!(
            "Pi reported reasoning level '{other}', which Tiles does not recognize; leaving it unchanged"
        ),
    }
}

/// `/skills`: lists the skills loaded by the daemon's agent
pub async fn show_skills(api: &DaemonApi) -> Result<()> {
    let skills = api.fetch_skills().await?;
    for line in skill_list_lines(&skills) {
        println!("{line}");
    }
    Ok(())
}

fn skill_list_lines(skills: &[Skill]) -> Vec<String> {
    if skills.is_empty() {
        return vec!["No skills found".to_owned()];
    }
    skills
        .iter()
        .enumerate()
        .map(|(index, skill)| {
            format!(
                "{}. {}{} - {}",
                (index + 1).purple(),
                "$".yellow(),
                skill.name.bright_green(),
                skill.description.bright_cyan()
            )
        })
        .collect()
}

/// Starts a fresh chat session in the daemon, returning the new session id
pub async fn start_new_session(api: &DaemonApi, modelfile: Option<&str>) -> Result<String> {
    api.create_session(modelfile).await
}

/// Sends a prompt through the daemon and streams the rendered reply to stdout
pub async fn send_prompt(api: &DaemonApi, message: &str) -> Result<()> {
    let mut stdout = io::stdout();
    let mut render_error: Option<io::Error> = None;
    api.stream_prompt(message, |event| {
        if render_error.is_none()
            && let Err(err) = render_prompt_event(&event, &mut stdout)
        {
            render_error = Some(err);
        }
    })
    .await?;
    if let Some(err) = render_error {
        return Err(err.into());
    }
    Ok(())
}

/// Renders one streamed daemon prompt event to a terminal writer
pub fn render_prompt_event(event: &PromptEvent, output: &mut impl Write) -> io::Result<()> {
    match event {
        PromptEvent::TextStart => {
            writeln!(output)?;
            writeln!(output, "{}\n", "**[Answer]**".bold())?;
        }
        PromptEvent::TextDelta(delta) => {
            write!(output, "{delta}")?;
            output.flush()?;
        }
        PromptEvent::ThinkingStart => {
            writeln!(output)?;
            writeln!(output, "{}\n", "**[Reasoning]**".dimmed())?;
        }
        PromptEvent::ThinkingDelta(delta) => {
            write!(output, "{}", delta.dimmed())?;
            output.flush()?;
        }
        PromptEvent::ThinkingEnd => {
            writeln!(output)?;
        }
        PromptEvent::ToolcallStart => {
            writeln!(output)?;
            writeln!(output, "{}", "**[Tool Calling]**".dimmed())?;
        }
        PromptEvent::ToolcallDelta(delta) => {
            write!(output, "{}", delta.dimmed())?;
            output.flush()?;
        }
        PromptEvent::TurnEnd => {
            writeln!(output, "\n")?;
        }
        PromptEvent::SaveFailed(reason) => {
            writeln!(
                output,
                "\n{}",
                format!("Couldn't save chat: {reason}").yellow()
            )?;
        }
        PromptEvent::Error(reason) => {
            writeln!(output, "\n{}", format!("Error: {reason}").red())?;
        }
        PromptEvent::TextEnd | PromptEvent::ToolcallEnd | PromptEvent::AgentSettled => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::api::{ChatMessage, SessionDetails};

    use super::*;

    #[test]
    fn sessions_are_numbered_from_one_with_id_and_name() {
        let sessions = [
            Session {
                id: "id-b".to_owned(),
                name: "what is 2+2".to_owned(),
            },
            Session {
                id: "id-a".to_owned(),
                name: "hello".to_owned(),
            },
        ];

        assert_eq!(
            session_list_lines(&sessions),
            ["1.\tid-b\twhat is 2+2", "2.\tid-a\thello"]
        );
    }

    #[test]
    fn no_sessions_print_nothing() {
        assert!(session_list_lines(&[]).is_empty());
    }

    #[test]
    fn a_shared_chat_prints_its_link() {
        let outcome = ShareOutcome::Shared {
            url: "https://tiles.run/share/abc".to_owned(),
        };

        assert_eq!(
            share_outcome_line(&outcome),
            "successfully posted at https://tiles.run/share/abc"
        );
    }

    #[test]
    fn a_missing_session_is_said_plainly() {
        assert_eq!(
            share_outcome_line(&ShareOutcome::NoSuchSession),
            "Session doesn't exist or not started yet"
        );
    }

    #[test]
    fn status_lines_show_defaults_without_session_or_atproto_login() {
        let lines = status_lines(Path::new("/tmp/tiles"), None, "model", "low", None);

        assert_eq!(
            lines,
            [
                "Session:          \tSession not started yet",
                "Model:            \tmodel",
                "Reasoning:        \tlow",
                "Working Directory:\t/tmp/tiles",
                "ATProto:          \tNot logged-in",
            ]
        );
    }

    #[test]
    fn status_lines_include_session_and_atproto_login() {
        let session = Session {
            id: "session-1".to_owned(),
            name: "First chat".to_owned(),
        };
        let signed_in = AtprotoAccount {
            handle: "alice.test".to_owned(),
            did: "did:plc:alice".to_owned(),
        };

        let lines = status_lines(
            Path::new("/work/tiles"),
            Some(&session),
            "llama",
            "low",
            Some(&signed_in),
        );

        assert!(lines[0].starts_with("Session:          \t"), "{lines:?}");
        assert!(lines[0].contains("First chat"), "{lines:?}");
        assert!(lines[0].contains("session-1"), "{lines:?}");
        assert_eq!(lines[1], "Model:            \tllama");
        assert_eq!(lines[3], "Working Directory:\t/work/tiles");
        assert!(lines[4].starts_with("ATProto:          \t"), "{lines:?}");
        assert!(lines[4].contains('@'), "{lines:?}");
        assert!(lines[4].contains("alice.test"), "{lines:?}");
        assert!(lines[4].contains("did:plc:alice"), "{lines:?}");
    }

    #[test]
    fn resume_requires_a_session_id_and_builds_history() {
        assert!(parse_resume_session_id(&["resume"]).is_err());
        assert_eq!(parse_resume_session_id(&["resume", "abc"]).unwrap(), "abc");

        let loaded = loaded_session_from_chats(
            "abc",
            SessionChats {
                chats: vec![
                    ChatMessage {
                        id: "c1".to_owned(),
                        content: "hi ".to_owned(),
                    },
                    ChatMessage {
                        id: "c2".to_owned(),
                        content: "there".to_owned(),
                    },
                ],
                sessions: vec![SessionDetails {
                    id: "abc".to_owned(),
                    name: "hi".to_owned(),
                    snapshot: Some("{}".to_owned()),
                }],
            },
        )
        .unwrap();

        assert_eq!(loaded.id, "abc");
        assert_eq!(loaded.name, "hi");
        assert_eq!(loaded.history, "hi there");
        assert_eq!(loaded.last_chat_id.as_deref(), Some("c2"));
        assert_eq!(loaded.snapshot.as_deref(), Some("{}"));
    }

    #[test]
    fn reasoning_parses_known_levels_and_formats_fallback() {
        assert!(parse_reasoning_level(&["reasoning"]).is_err());
        assert!(parse_reasoning_level(&["reasoning", "ultra"]).is_err());
        assert_eq!(
            parse_reasoning_level(&["reasoning", "High"]).unwrap(),
            "high"
        );
        assert_eq!(
            reasoning_outcome_line("medium"),
            "Reasoning settings updated successfully"
        );
        assert!(reasoning_outcome_line("off").contains("'off'"));
    }

    #[test]
    fn skill_list_formats_empty_and_loaded_skills() {
        assert_eq!(skill_list_lines(&[]), ["No skills found"]);

        let lines = skill_list_lines(&[Skill {
            name: "review".to_owned(),
            description: "Check a diff".to_owned(),
        }]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("review"));
        assert!(lines[0].contains("Check a diff"));
    }

    #[test]
    fn render_prompt_event_writes_reasoning_answer_and_errors() {
        let mut out = Vec::new();
        for event in [
            PromptEvent::ThinkingStart,
            PromptEvent::ThinkingDelta("plan".to_owned()),
            PromptEvent::ThinkingEnd,
            PromptEvent::TextStart,
            PromptEvent::TextDelta("42".to_owned()),
            PromptEvent::TurnEnd,
            PromptEvent::SaveFailed("disk full".to_owned()),
            PromptEvent::Error("aborted".to_owned()),
        ] {
            render_prompt_event(&event, &mut out).unwrap();
        }
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("**[Reasoning]**"));
        assert!(rendered.contains("plan"));
        assert!(rendered.contains("**[Answer]**"));
        assert!(rendered.contains("42"));
        assert!(rendered.contains("Couldn't save chat: disk full"));
        assert!(rendered.contains("Error: aborted"));
    }
}
