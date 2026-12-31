mod cli;
mod console;
mod logging;
mod ui;

use cipherstream::{
    Access, AppConfig, DomainResult, LibP2pNetworkService, control,
    file_transfer::AcceptPolicy,
    infrastructure::{
        data_dir::DataDir,
        network::{NetworkEvent, Relay},
    },
    node::Node,
    protocol::ContentId,
};
use clap::Parser;
use cli::{Cli, Commands, FolderCommands, RelayOptions, StartOptions};
use console::{Progress, format_size};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tracing::info;

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> DomainResult<()> {
    let data_dir = cli
        .data_dir
        .unwrap_or_else(|| AppConfig::default().data_directory);
    let data_dir = data_dir.as_path();

    if !matches!(
        cli.command,
        Commands::Start(_) | Commands::Relay(_) | Commands::Ui
    ) {
        logging::init_for_command(cli.quiet);
    }

    match cli.command {
        Commands::Start(options) => start(data_dir, options, cli.quiet).await?,
        // Returning also restores the terminal
        Commands::Ui => tokio::select! {
            result = terminated() => result?,
            result = ui::run(data_dir, false) => result?,
        },
        Commands::Status => {
            let status = control::status(data_dir).await?;
            println!("Peer ID: {}", status.peer_id);
            for address in status.addresses {
                println!("Address: {address}");
            }
        }
        Commands::Send { file, to } => send_file(data_dir, &file, to).await?,
        Commands::Share { files, access } => share_files(data_dir, files, access.into()).await?,
        Commands::Unshare { file } => unshare_file(data_dir, file).await?,
        Commands::Shared => {
            let files = control::shared_files(data_dir).await?;
            console::print_shared(&files);
        }
        Commands::Search { text, from } => {
            let files = control::search(data_dir, text, from).await?;
            console::print_found(&files);
        }
        Commands::Get {
            file, from, access, ..
        } => get_file(data_dir, file, from, access.map(Into::into)).await?,
        Commands::Folder(command) => folder(data_dir, command).await?,
        Commands::Transfers => {
            let transfers = control::transfers(data_dir).await?;
            console::print_transfers(&transfers);
        }
        Commands::Accept { id } => {
            control::answer_offer(data_dir, id, true).await?;
            println!("Accepted transfer {id}");
        }
        Commands::Refuse { id } => {
            control::answer_offer(data_dir, id, false).await?;
            println!("Refused transfer {id}");
        }
        Commands::Cancel { id } => {
            control::cancel_transfer(data_dir, id).await?;
            println!("Cancelled transfer {id}");
        }
        Commands::Connect { peer } => {
            let peer_id = control::connect(data_dir, peer).await?;
            println!("Connected to {peer_id}");
        }
        Commands::Peers { all } => {
            let peers = control::peers(data_dir).await?;
            console::print_peers(&peers, all);
        }
        Commands::Relay(options) => relay(data_dir, options, cli.quiet).await?,
        Commands::Discover {
            duration_secs,
            port,
        } => discover(duration_secs, port).await?,
    }
    Ok(())
}

/// Run a node until the user ends it
async fn start(data_dir: &Path, options: StartOptions, quiet: bool) -> DomainResult<()> {
    let interactive = options.interactive;
    if interactive {
        ui::check_terminal()?;
    }
    // First, as everything else would write to the files of another node that is
    // already running
    let dir = DataDir::open(data_dir)?;
    // This guard needs to stay in scope, otherwise logs stop writing.
    let _guard = logging::init_for_node(&data_dir.join("logs"), quiet, !interactive)?;
    info!("Starting node...");

    let download_dir = options
        .download_dir
        .unwrap_or_else(|| data_dir.join("downloads"));
    let mut config = AppConfig {
        default_port: options.port,
        data_directory: data_dir.into(),
        // Commands that run in other directories show where files are
        download_directory: std::path::absolute(download_dir)?,
        ..AppConfig::default()
    };
    if options.local_only {
        config.network.stay_local();
    }
    config.network.relays = options.relay;

    config.validate()?;
    config.ensure_directories()?;
    info!("Using data directory: {}", data_dir.display());

    let policy = AcceptPolicy {
        everyone: options.accept_all,
        peers: options.accept_from.into_iter().collect(),
        ask: interactive || console::can_ask(),
    };
    let ask = policy.ask && !interactive;
    let node = Node::start(Arc::new(config), dir, policy).await?;
    // The addresses are logged separately, as the port can be chosen by the system
    info!("Node started");

    // Returning, rather than being killed, flushes the log file
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        result = terminated() => result?,
        () = console::ask_about_files(node.transfers()), if ask => {}
        result = ui::run(data_dir, true), if interactive => result?,
    }
    info!("Shutting down");
    Ok(())
}

/// Run a relay until the user ends it
async fn relay(data_dir: &Path, options: RelayOptions, quiet: bool) -> DomainResult<()> {
    let dir = DataDir::open(data_dir)?;
    let _guard = logging::init_for_node(&data_dir.join("logs"), quiet, true)?;
    let access = Access::from(options.users);
    let relay = Relay::new(options.port, &access, dir)?;
    info!("Can be used by {}", console::describe_access(&access));

    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        result = terminated() => result?,
        () = relay.run() => {}
    }
    info!("Shutting down");
    Ok(())
}

/// Returns when the system asks this program to end, such as `kill` does
async fn terminated() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        signal(SignalKind::terminate())?.recv().await;
        Ok(())
    }
    #[cfg(not(unix))]
    std::future::pending().await
}

/// Have the running node send a file, and show the progress until it is received
async fn send_file(data_dir: &Path, file: &Path, peer: String) -> DomainResult<()> {
    // The node runs in another directory
    let path = std::path::absolute(file)?;
    let mut progress = Progress::new();
    let report = |transfer: &_| progress.show(transfer);
    let interrupted = tokio::signal::ctrl_c();
    let end = control::send_file(data_dir, path, peer, interrupted, report).await;
    drop(progress);
    console::report_end(&end?)
}

async fn share_files(data_dir: &Path, files: Vec<PathBuf>, access: Access) -> DomainResult<()> {
    for file in files {
        let path = std::path::absolute(file)?;
        let own = control::share_file(data_dir, path, access.clone()).await?;
        let (size, access) = (format_size(own.size), console::describe_access(&own.access));
        println!("Sharing {} ({size}) with {access}", own.name);
        println!("To get it, use: cipherstream get {}", own.file);
    }
    Ok(())
}

/// Stop sharing `file`, which is the ID of one or the path to one
async fn unshare_file(data_dir: &Path, file: String) -> DomainResult<()> {
    let file = match ContentId::from_hex(&file) {
        Some(_) => file,
        None => std::path::absolute(&file)?.display().to_string(),
    };
    let own = control::unshare_file(data_dir, file).await?;
    println!("Stopped sharing {}", own.name);
    Ok(())
}

/// Have the running node get a file, and show the progress until it is there
async fn get_file(
    data_dir: &Path,
    file: String,
    from: Vec<String>,
    share: Option<Access>,
) -> DomainResult<()> {
    let mut progress = Progress::new();
    let report = |transfer: &_| progress.show(transfer);
    let interrupted = tokio::signal::ctrl_c();
    let end = control::get_file(data_dir, file, from, share, interrupted, report).await;
    drop(progress);
    console::report_end(&end?)
}

async fn folder(data_dir: &Path, command: FolderCommands) -> DomainResult<()> {
    let hint = "To see its state, use: cipherstream folder list";
    match command {
        FolderCommands::Share { path, name, access } => {
            let path = std::path::absolute(path)?;
            let access = Access::from(access);
            let shared_with = console::describe_access(&access);
            let folder = control::share_folder(data_dir, path, name, access).await?;
            let status = control::status(data_dir).await?;
            println!(
                "Sharing {} as {} with {shared_with}",
                folder.path, folder.name
            );
            println!(
                "To get a copy, use: cipherstream folder sync {} {:?} FOLDER",
                status.peer_id, folder.name
            );
            println!("{hint}");
        }
        FolderCommands::Sync { peer, name, path } => {
            let path = std::path::absolute(path)?;
            let folder = control::sync_folder(data_dir, peer, name, path).await?;
            println!("Syncing {} to {}", folder.name, folder.path);
            println!("{hint}");
        }
        FolderCommands::List => console::print_folders(&control::folders(data_dir).await?),
        FolderCommands::Remove { path } => {
            let path = std::path::absolute(path)?;
            for folder in control::remove_folder(data_dir, path).await? {
                let action = match folder.peer {
                    Some(_) => "syncing",
                    None => "sharing",
                };
                println!("Stopped {action} {}", folder.path);
            }
        }
    }
    Ok(())
}

/// Look for peers with a network of its own, so this needs no running node
async fn discover(duration_secs: u64, port: u16) -> DomainResult<()> {
    info!("Discovering peers for {duration_secs} seconds...");

    // Minimal ephemeral setup to leverage the network service
    let mut config = AppConfig {
        default_port: port,
        ..AppConfig::default()
    };
    // It is not worth it for a few seconds
    config.network.port_mapping = false;
    let network_service = LibP2pNetworkService::new(Arc::new(config))
        .await
        .map_err(|e| format!("Failed to create network service: {}", e))?;

    network_service.start(port).await?;

    let events = network_service
        .collect_events_for(Duration::from_secs(duration_secs))
        .await;

    println!("Discovered {} events:", events.len());
    for ev in events {
        match ev {
            NetworkEvent::PeerDiscovered(pid) => {
                println!("Peer discovered: {}", pid);
            }
            NetworkEvent::PeerConnected(pid) => {
                println!("Peer connected: {}", pid);
            }
            NetworkEvent::PeerDisconnected(pid) => {
                println!("Peer disconnected: {}", pid);
            }
            NetworkEvent::GossipMessage { from, topic, .. } => {
                println!("Gossip message from {} on topic {}", from, topic);
            }
        }
    }
    Ok(())
}
