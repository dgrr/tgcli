use clap::Parser;

#[derive(Parser, Debug)]
#[command(
    name = "tgcli-mcp",
    version,
    about = "MCP server for tgcli over stdio (no CLI subcommands)"
)]
struct McpCli {
    /// Store directory
    #[arg(long, env = "TGCLI_STORE", default_value = tgcli::DEFAULT_STORE, hide_env = true)]
    store: String,

    /// Require "<name> (<id>)" targets on write tools and verify them against Telegram
    #[arg(long)]
    human: bool,
}

#[tokio::main]
async fn main() {
    env_logger::init();

    if tgcli::is_mcp_worker() {
        tgcli::run_mcp_worker().await;
        return;
    }

    let cli = McpCli::parse();
    let store_dir = tgcli::expand_home(&cli.store);
    if let Err(e) = tgcli::run_mcp_server(store_dir, cli.human).await {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}
