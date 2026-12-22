pub mod auth;
pub mod chats;
pub mod clear;
pub mod completions;
pub mod contacts;
pub mod daemon;
pub mod daemon_service;
pub mod drafts;
pub mod export;
pub mod folders;
pub mod login;
pub mod mcp;
pub mod messages;
pub mod polls;
pub mod profile;
pub mod read;
pub mod send;
pub mod skill;
pub mod stickers;
pub mod sync;
pub mod topics;
pub mod typing;
pub mod users;
pub mod version;
pub mod wipe;

use crate::Cli;
use clap::Subcommand;

#[derive(Subcommand, Debug, Clone)]
pub enum Command {
    /// Authenticate with Telegram
    Auth(auth::AuthArgs),
    /// Sync chats and messages from Telegram
    #[command(subcommand_negates_reqs = true)]
    Sync(sync::SyncArgs),
    /// Run persistent daemon for real-time message sync
    Daemon(daemon::DaemonArgs),

    /// Run the daemon as a background service
    DaemonService(daemon_service::DaemonServiceArgs),
    /// Clear local database (keeps session)
    Clear(clear::ClearArgs),
    /// Wipe local database file (keeps session)
    Wipe(wipe::WipeArgs),
    /// Browse, organize and moderate chats
    Chats {
        #[command(subcommand)]
        cmd: chats::ChatsCommand,
    },
    /// Read, search, edit and delete messages
    Messages {
        #[command(subcommand)]
        cmd: messages::MessagesCommand,
    },
    /// Send a message
    Send(send::SendArgs),
    /// Search and show contacts
    Contacts {
        #[command(subcommand)]
        cmd: contacts::ContactsCommand,
    },
    /// Mark messages as read
    Read(read::ReadArgs),
    /// List, show, and search stickers
    Stickers {
        #[command(subcommand)]
        cmd: stickers::StickersCommand,
    },
    /// Create and vote in polls
    Polls {
        #[command(subcommand)]
        cmd: polls::PollsCommand,
    },
    /// List and show forum topics
    Topics {
        #[command(subcommand)]
        cmd: topics::TopicsCommand,
    },
    /// Manage chat folders (filters)
    Folders {
        #[command(subcommand)]
        cmd: folders::FoldersCommand,
    },
    /// Show user info, block and unblock users
    Users {
        #[command(subcommand)]
        cmd: users::UsersCommand,
    },
    /// Send typing indicator
    Typing(typing::TypingArgs),
    /// View and update your profile
    Profile {
        #[command(subcommand)]
        cmd: profile::ProfileCommand,
    },
    /// Export chat history to file
    Export(export::ExportArgs),
    /// Manage message drafts
    Drafts {
        #[command(subcommand)]
        cmd: drafts::DraftsCommand,
    },
    /// Print or install the guide for coding agents
    Skill {
        #[command(subcommand)]
        cmd: skill::SkillCommand,
    },
    /// Serve tgcli as an MCP server over stdio
    Mcp(mcp::McpArgs),
    /// Show version info
    Version,
    /// Generate shell completions
    Completions {
        /// Shell type to generate completions for
        #[arg(value_enum)]
        shell: completions::ShellType,
    },
}

pub async fn run(cli: Cli) -> anyhow::Result<()> {
    match &cli.command {
        Command::Auth(args) => auth::run(&cli, args).await,
        Command::Sync(args) => sync::run(&cli, args).await,
        Command::Daemon(args) => daemon::run(&cli, args).await,
        Command::DaemonService(subcmd) => daemon_service::run(&cli, subcmd).await,
        Command::Clear(args) => clear::run(&cli, args).await,
        Command::Wipe(args) => wipe::run(&cli, args).await,
        Command::Chats { cmd } => chats::run(&cli, cmd).await,
        Command::Messages { cmd } => messages::run(&cli, cmd).await,
        Command::Send(args) => send::run(&cli, args).await,
        Command::Contacts { cmd } => contacts::run(&cli, cmd).await,
        Command::Read(args) => read::run(&cli, args).await,
        Command::Stickers { cmd } => stickers::run(&cli, cmd).await,
        Command::Polls { cmd } => polls::run(&cli, cmd).await,
        Command::Topics { cmd } => topics::run(&cli, cmd).await,
        Command::Folders { cmd } => folders::run(&cli, cmd).await,
        Command::Users { cmd } => users::run(&cli, cmd).await,
        Command::Typing(args) => typing::run(&cli, args).await,
        Command::Profile { cmd } => profile::run(&cli, cmd).await,
        Command::Export(args) => export::run(&cli, args).await,
        Command::Drafts { cmd } => drafts::run(&cli, cmd).await,
        Command::Skill { cmd } => skill::run(&cli, cmd),
        Command::Mcp(args) => mcp::run(&cli, args).await,
        Command::Version => {
            version::run(&cli);
            Ok(())
        }
        Command::Completions { shell } => completions::run(shell),
    }
}
