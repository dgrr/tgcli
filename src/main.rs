#[tokio::main]
async fn main() {
    env_logger::init();
    tgcli::run_cli(std::env::args_os().collect()).await;
}
