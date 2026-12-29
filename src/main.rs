mod console;
mod ui;

use clap::{Parser, Subcommand};
use console::{Progress, format_size};
use libp2p::PeerId;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tracing::info;

// Added for tracing file logging
use tracing_appender::{
    non_blocking::WorkerGuard,
    rolling::{RollingFileAppender, Rotation},
};
use tracing_subscriber::{
    EnvFilter, Layer,
    fmt::{self, writer::BoxMakeWriter},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

// Use new modular structure
use cipherstream::{
    control,
    core::traits::{DomainResult, NetworkService},
    file_transfer::{AcceptPolicy, ContentId},
    infrastructure::{
        AppConfig, InMemoryEventPublisher, LibP2pNetworkService, data_dir::DataDir,
        network::NetworkEvent,
    },
    node::Node,
};

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Cli {
    /// Only log warnings and errors, whatever the environment says
    #[arg(long, global = true, default_value_t = false)]
    quiet: bool,

    /// Where the node keeps its identity and other data. Commands use the node
    /// that is running in this directory. [default: .cipherstream in the home
    /// directory]
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start a new peer node
    Start {
        /// Port to listen on (0 picks a free one)
        #[arg(short, long, default_value_t = 8000)]
        port: u16,

        /// Stay off the public DHT. Other peers then need to be on the local
        /// network, or connected to by address.
        #[arg(long)]
        local_only: bool,

        /// Accept all files from this peer ID without asking (repeatable).
        /// Other files are refused if there is no terminal to ask in.
        #[arg(long, value_name = "PEER_ID")]
        accept_from: Vec<PeerId>,

        /// Accept all files from anybody without asking
        #[arg(long)]
        accept_all: bool,

        /// Where to store received files. [default: downloads in the data
        /// directory]
        #[arg(long, value_name = "DIR")]
        download_dir: Option<PathBuf>,

        /// Show peers and transfers, as "ui" does, rather than the log. The node
        /// stops when this is closed.
        #[arg(short, long)]
        interactive: bool,
    },
    /// Watch and control the running node in a live view. It goes on running when
    /// this is closed. Meanwhile it asks about files that it would refuse.
    Ui,
    /// Show the peer ID and addresses of the running node
    Status,
    /// Send a file to a peer, continuing where it stopped if it was interrupted
    Send {
        file: PathBuf,

        /// Peer ID or address, for example /ip4/192.0.2.1/tcp/8000
        #[arg(short, long, value_name = "PEER")]
        to: String,
    },
    /// Share files with everybody: any peer that connects to the running node can
    /// find and get them, without asking. They stay where they are, and are shared
    /// until they are changed, removed or unshared.
    Share {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Stop sharing a file
    Unshare {
        /// Path or ID of the file, as listed by "shared"
        file: String,
    },
    /// List the files that the running node shares
    Shared,
    /// Find files that peers share. This asks those that are connected or on the
    /// local network. Each returns up to 256 matches, so search for a part of the
    /// name if one shares more.
    Search {
        /// Part of the name, in upper or lower case. [default: any name]
        #[arg(default_value = "", hide_default_value = true)]
        text: String,

        /// Also ask this peer, given by its ID or address (repeatable)
        #[arg(short, long, value_name = "PEER")]
        from: Vec<String>,
    },
    /// Get a file from all peers that share it, at the same time
    Get {
        /// ID of the file, as listed by "search"
        #[arg(value_name = "ID")]
        file: String,

        /// Also ask this peer, given by its ID or address (repeatable)
        #[arg(short, long, value_name = "PEER")]
        from: Vec<String>,

        /// Then share the file with everybody as well
        #[arg(long)]
        share: bool,
    },
    /// Share folders, and keep copies of those that others share
    #[command(subcommand)]
    Folder(FolderCommands),
    /// List the files that are being sent and received, and recent ones
    Transfers,
    /// Accept a file that another peer wants to send
    Accept {
        /// ID of the transfer, as listed by "transfers"
        id: u64,
    },
    /// Refuse a file that another peer wants to send
    Refuse {
        /// ID of the transfer, as listed by "transfers"
        id: u64,
    },
    /// Cancel sending or receiving a file
    Cancel {
        /// ID of the transfer, as listed by "transfers"
        id: u64,
    },
    /// Connect the running node to a peer
    Connect {
        /// Peer ID or address, for example /ip4/192.0.2.1/tcp/8000
        peer: String,
    },
    /// List the peers of the running node
    Peers {
        /// Include peers that do not run CipherStream. Nodes connect to these to
        /// take part in the public DHT.
        #[arg(short, long)]
        all: bool,
    },
    /// Discover peers for a short period and print events
    Discover {
        /// Duration in seconds to listen for discovery events
        #[arg(short = 'd', long = "duration", default_value_t = 5)]
        duration_secs: u64,
        /// Port to bind temporarily (0 picks a free one)
        #[arg(short, long, default_value_t = 0)]
        port: u16,
    },
}

#[derive(Subcommand)]
enum FolderCommands {
    /// Share a folder with everybody: any peer that connects to the running node and
    /// knows its name can get what is in it, without asking. Hidden files and links
    /// are left out.
    Share {
        #[arg(value_name = "FOLDER")]
        path: PathBuf,

        /// What others use to get it [default: name of the folder]
        #[arg(short, long)]
        name: Option<String>,
    },
    /// Keep a copy of a folder that a peer shares, which gets all new and changed
    /// files. Nothing is deleted from it, and files that you change stay as they are.
    Sync {
        /// Peer ID or address, for example /ip4/192.0.2.1/tcp/8000
        peer: String,

        /// Name that the peer shares the folder by
        name: String,

        /// Where to keep the copy
        #[arg(value_name = "FOLDER")]
        path: PathBuf,
    },
    /// List the folders that the running node shares or syncs
    List,
    /// Stop sharing or syncing a folder. The files in it stay.
    Remove {
        #[arg(value_name = "FOLDER")]
        path: PathBuf,
    },
}

/// Log a node to files in `log_dir`, and unless there is something else in the
/// terminal, to standard output.
///
/// Returns a WorkerGuard that must be kept alive for logs to be written
fn init_node_logging(log_dir: &Path, quiet: bool, console: bool) -> DomainResult<WorkerGuard> {
    const FILE_PREFIX: &str = "cipherstream_node";

    // File rotation policy
    let roll_env = std::env::var("CIPHERSTREAM_LOG_ROLL").unwrap_or_else(|_| "daily".to_string());
    let file_appender = RollingFileAppender::builder()
        .rotation(match roll_env.as_str() {
            "hourly" => Rotation::HOURLY,
            _ => Rotation::DAILY,
        })
        .filename_prefix(FILE_PREFIX)
        .build(log_dir)
        .map_err(|e| format!("Failed to log to {}: {e}", log_dir.display()))?;
    let (non_blocking_appender, guard) = tracing_appender::non_blocking(file_appender);

    // File format (text or json)
    let file_json = std::env::var("CIPHERSTREAM_LOG_FILE_FORMAT")
        .ok()
        .as_deref()
        == Some("json");
    let file_layer = if file_json {
        fmt::layer()
            .json()
            .with_writer(non_blocking_appender)
            .with_ansi(false)
            .boxed()
    } else {
        fmt::layer()
            .with_writer(non_blocking_appender)
            .with_ansi(false)
            .boxed()
    };

    tracing_subscriber::registry()
        .with(log_filter(quiet, "info"))
        .with(console.then(|| console_layer(BoxMakeWriter::new(std::io::stdout))))
        .with(file_layer)
        .init();

    Ok(guard)
}

/// Log a command to standard error, so that its output can be used by scripts
fn init_command_logging(quiet: bool) {
    let console_layer =
        console_layer(BoxMakeWriter::new(std::io::stderr)).with_filter(log_filter(quiet, "warn"));
    tracing_subscriber::registry().with(console_layer).init();
}

fn console_layer<S>(writer: BoxMakeWriter) -> Box<dyn Layer<S> + Send + Sync>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    let console_json = std::env::var("CIPHERSTREAM_LOG_FORMAT").ok().as_deref() == Some("json");
    if console_json {
        fmt::layer().json().with_writer(writer).boxed()
    } else {
        fmt::layer().with_writer(writer).boxed()
    }
}

/// Determine log level with priority:
/// 1) quiet flag -> force warnings
/// 2) CIPHERSTREAM_LOG_LEVEL env var
/// 3) RUST_LOG env var
/// 4) the given default
fn log_filter(quiet: bool, default: &str) -> EnvFilter {
    if quiet {
        EnvFilter::new("warn,libp2p_swarm=warn")
    } else if let Ok(level) = std::env::var("CIPHERSTREAM_LOG_LEVEL") {
        EnvFilter::new(format!("{level},libp2p_swarm=warn"))
    } else {
        EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(format!("{default},libp2p_swarm=warn")))
    }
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

/// Have the running node get a file, and show the progress until it is there
async fn get_file(
    data_dir: &Path,
    file: String,
    from: Vec<String>,
    share: bool,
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
        FolderCommands::Share { path, name } => {
            let path = std::path::absolute(path)?;
            let folder = control::share_folder(data_dir, path, name).await?;
            let status = control::status(data_dir).await?;
            println!("Sharing {} as {}", folder.path, folder.name);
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

    if !matches!(cli.command, Commands::Start { .. } | Commands::Ui) {
        init_command_logging(cli.quiet);
    }

    match cli.command {
        Commands::Start {
            port,
            local_only,
            accept_from,
            accept_all,
            download_dir,
            interactive,
        } => {
            if interactive {
                ui::check_terminal()?;
            }
            // First, as everything else would write to the files of another node
            // that is already running
            let dir = DataDir::open(&data_dir)?;
            // This guard needs to stay in scope, otherwise logs stop writing.
            let _guard = init_node_logging(&data_dir.join("logs"), cli.quiet, !interactive)?;
            info!("Starting node...");

            // Create application configuration
            let download_dir = download_dir.unwrap_or_else(|| data_dir.join("downloads"));
            let mut config = AppConfig {
                default_port: port,
                data_directory: data_dir.clone(),
                // Commands that run in other directories show where files are
                download_directory: std::path::absolute(download_dir)?,
                ..AppConfig::default()
            };
            if local_only {
                config.network.bootstrap_peers.clear();
            }

            config.validate()?;
            config.ensure_directories()?;
            info!("Using data directory: {}", data_dir.display());

            let event_publisher = Arc::new(InMemoryEventPublisher::new());
            let policy = AcceptPolicy {
                everyone: accept_all,
                peers: accept_from.into_iter().collect(),
                ask: interactive || console::can_ask(),
            };
            let ask = policy.ask && !interactive;
            let node = Node::start(Arc::new(config), event_publisher, dir, policy).await?;
            // The addresses are logged separately, as the port can be chosen by the system
            info!("Node started");

            // Returning, rather than being killed, flushes the log file
            tokio::select! {
                result = tokio::signal::ctrl_c() => result?,
                result = terminated() => result?,
                () = console::ask_about_files(node.transfers()), if ask => {}
                result = ui::run(&data_dir, true), if interactive => result?,
            }
            info!("Shutting down");
        }
        // Returning also restores the terminal
        Commands::Ui => tokio::select! {
            result = terminated() => result?,
            result = ui::run(&data_dir, false) => result?,
        },
        Commands::Status => {
            let status = control::status(&data_dir).await?;
            println!("Peer ID: {}", status.peer_id);
            for address in status.addresses {
                println!("Address: {address}");
            }
        }
        Commands::Send { file, to } => send_file(&data_dir, &file, to).await?,
        Commands::Share { files } => {
            for file in files {
                let path = std::path::absolute(file)?;
                let own = control::share_file(&data_dir, path).await?;
                println!("Sharing {} ({})", own.name, format_size(own.size));
                println!("To get it, use: cipherstream get {}", own.file);
            }
        }
        Commands::Unshare { file } => {
            let file = match ContentId::from_hex(&file) {
                Some(_) => file,
                None => std::path::absolute(&file)?.display().to_string(),
            };
            let own = control::unshare_file(&data_dir, file).await?;
            println!("Stopped sharing {}", own.name);
        }
        Commands::Shared => {
            let files = control::shared_files(&data_dir).await?;
            console::print_shared(&files);
        }
        Commands::Search { text, from } => {
            let files = control::search(&data_dir, text, from).await?;
            console::print_found(&files);
        }
        Commands::Get { file, from, share } => get_file(&data_dir, file, from, share).await?,
        Commands::Folder(command) => folder(&data_dir, command).await?,
        Commands::Transfers => {
            let transfers = control::transfers(&data_dir).await?;
            console::print_transfers(&transfers);
        }
        Commands::Accept { id } => {
            control::answer_offer(&data_dir, id, true).await?;
            println!("Accepted transfer {id}");
        }
        Commands::Refuse { id } => {
            control::answer_offer(&data_dir, id, false).await?;
            println!("Refused transfer {id}");
        }
        Commands::Cancel { id } => {
            control::cancel_transfer(&data_dir, id).await?;
            println!("Cancelled transfer {id}");
        }
        Commands::Connect { peer } => {
            let peer_id = control::connect(&data_dir, peer).await?;
            println!("Connected to {peer_id}");
        }
        Commands::Peers { all } => {
            let peers = control::peers(&data_dir).await?;
            console::print_peers(&peers, all);
        }
        Commands::Discover {
            duration_secs,
            port,
        } => {
            info!("Discovering peers for {} seconds...", duration_secs);

            // Minimal ephemeral setup to leverage the network service
            let config = AppConfig {
                default_port: port,
                ..AppConfig::default()
            };
            let event_publisher = Arc::new(InMemoryEventPublisher::new());
            let network_service = LibP2pNetworkService::new(Arc::new(config), event_publisher)
                .await
                .map_err(|e| format!("Failed to create network service: {}", e))?;

            network_service.start_listening(port).await?;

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
        }
    }

    Ok(())
}
