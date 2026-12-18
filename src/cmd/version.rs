use crate::out;
use crate::Cli;

pub fn run(cli: &Cli) {
    let version = env!("CARGO_PKG_VERSION");
    if cli.output.is_json() {
        let _ = out::write_json(&serde_json::json!({ "version": version }));
    } else {
        println!("tgcli {version}");
    }
}
