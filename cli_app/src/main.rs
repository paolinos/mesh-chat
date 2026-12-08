mod ui;

// The whole engine lives in the core library. Importing these at the crate root
// keeps the existing `crate::database::…`, `crate::network::…`, `crate::worker::…`
// and `crate::files::…` paths in ui/ working unchanged.
use mesh_core::{database, files, identity, logging, network, worker};

use std::{
    error::Error,
    fs,
    path::PathBuf,
    time::Duration,
};
use tokio::sync::mpsc;

const DATA_DIR: &str = "data";

#[derive(Debug, PartialEq, Eq)]
enum Cli {
    Run { data_dir: PathBuf, simple: bool },
    Help,
    Error(String),
}

fn parse_args_from<I>(args: I) -> Cli
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter().skip(1);
    let mut data_dir = PathBuf::from(DATA_DIR);
    let mut simple = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => match args.next() {
                Some(path) => data_dir = PathBuf::from(path),
                None => return Cli::Error("--data-dir requires a path".to_string()),
            },
            "--simple" => simple = true,
            "-h" | "--help" => return Cli::Help,
            other => return Cli::Error(format!("unknown argument: {other}")),
        }
    }
    Cli::Run { data_dir, simple }
}

fn print_usage() {
    println!("Usage: mesh-chat [--data-dir DIR] [--simple]");
    println!();
    println!("  --data-dir DIR  where identity.key and chat.db live; default: data");
    println!("  --simple        plain line-by-line CLI instead of the full-screen TUI");
    println!("  -h, --help      show this help");
    println!();
    println!("Run two instances on one laptop with separate data dirs, e.g.");
    println!("  cargo run -- --data-dir data/alice");
    println!("  cargo run -- --data-dir data/bob");
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let (data_dir, simple) = match parse_args_from(std::env::args()) {
        Cli::Run { data_dir, simple } => (data_dir, simple),
        Cli::Help => {
            print_usage();
            return Ok(());
        }
        Cli::Error(message) => {
            eprintln!("{message}\n");
            print_usage();
            std::process::exit(2);
        }
    };
    fs::create_dir_all(&data_dir)?;
    logging::init_logging(&logging::log_path(&data_dir))?;

    let username = ui::cli::prompt_username()?;
    let identity_path = identity::identity_path(&data_dir);
    let keypair = identity::load_or_create_identity(&identity_path)?;

    let (command_tx, command_rx) = mpsc::channel(64);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let network = network::spawn(keypair, username.clone(), command_rx, event_tx)?;

    tracing::info!(
        peer_id = %network.peer_id,
        identity = %identity_path.display(),
        "identity loaded"
    );

    // One worker owns chat.db. Network events are mirrored to it before the UI sees them, so
    // presence flushes the outbox even while the TUI is redrawing.
    let (store, worker) = worker::Store::spawn(
        &data_dir.join("chat.db"),
        data_dir.clone(),
        network.peer_id,
        username.clone(),
        command_tx.clone(),
    )?;
    let worker::WorkerHandle { events, task: worker_task } = worker;
    let (ui_event_tx, ui_event_rx) = mpsc::channel(128);
    let relay_store = store.clone();
    let relay = tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            relay_store.observe_network_event(&event);
            if ui_event_tx.send(event).await.is_err() {
                break;
            }
        }
    });

    let ui_result = if simple {
        println!(
            "Identity: {} (saved in {})",
            network.peer_id,
            identity_path.display()
        );
        drop(events);
        ui::cli::run(
            network.peer_id,
            username,
            command_tx.clone(),
            ui_event_rx,
            store.clone(),
        )
        .await
    } else {
        ui::run(
            network.peer_id,
            username,
            command_tx.clone(),
            ui_event_rx,
            store.clone(),
            events,
        )
        .await
    };

    let _ = command_tx.send(network::NetworkCommand::Shutdown).await;
    if tokio::time::timeout(Duration::from_secs(2), network.task)
        .await
        .is_err()
    {
        eprintln!("warning: network task did not stop within 2 seconds");
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), relay).await;
    store.shutdown();
    if tokio::time::timeout(Duration::from_secs(2), worker_task)
        .await
        .is_err()
    {
        eprintln!("warning: database worker did not stop within 2 seconds");
    }
    ui_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_data_dir_argument() {
        assert_eq!(
            parse_args_from(["mesh-chat".to_string()]),
            Cli::Run {
                data_dir: PathBuf::from(DATA_DIR),
                simple: false,
            }
        );
        assert_eq!(
            parse_args_from([
                "mesh-chat".to_string(),
                "--data-dir".to_string(),
                "data/alice".to_string(),
                "--simple".to_string(),
            ]),
            Cli::Run {
                data_dir: PathBuf::from("data/alice"),
                simple: true,
            }
        );
        assert_eq!(
            parse_args_from(["mesh-chat".to_string(), "--help".to_string()]),
            Cli::Help
        );
        assert!(matches!(
            parse_args_from(["mesh-chat".to_string(), "--data-dir".to_string()]),
            Cli::Error(_)
        ));
    }
}
