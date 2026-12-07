//! The Tiles command line: what it reads from the terminal, asks the daemon, and prints

mod api;
mod atproto;
mod browser;
mod commands;
mod download;
mod help;
mod input;
mod sse;

pub use api::{
    AgentModelInfo, AgentState, AtprotoAccount, DaemonApi, LocalAccount, ModelLoadOutcome,
    PromptEvent, RemoteInferenceShare, RemoteInferenceStatus, Session, Skill,
};
pub use atproto::{sign_in, sign_out};
pub use browser::open_in_browser;
pub use commands::account::{create_account, set_account_nickname, show_account};
pub use commands::config::{get_setting, list_settings, reset_settings, set_settings};
pub use commands::data::set_data_path;
pub use commands::ftue::{print_banner, run_ftue};
pub use commands::link::{create_link, join_link, list_linked_devices, revoke_peer};
pub use commands::network::{show_network_status, start_network, stop_network, sync_with_peer};
pub use commands::remote::{
    connect_remote_inference, disconnect_remote_inference, share_remote_inference,
    show_remote_inference_status, unshare_remote_inference,
};
pub use commands::repl::{
    load_session_history, render_prompt_event, resume_daemon_session, send_prompt,
    set_reasoning_command, share_session_command, show_session_list, show_skills, show_status,
    start_new_session,
};
pub use commands::run::{RunOptions, run};
pub use commands::server::{set_server_daemon, start_server, stop_server};
pub use commands::ui::open_web_ui;
pub use input::{InputType, TilesHinter, create_line_editor, handle_input};
pub use sse::{take_events_bytes, take_raw_events_bytes};
