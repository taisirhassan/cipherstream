//! The commands and their options. The comments are what `--help` shows.

use clap::{Args, Parser, Subcommand};
use libp2p::PeerId;
use std::path::PathBuf;

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
pub struct Cli {
    /// Only log warnings and errors, whatever the environment says
    #[arg(long, global = true, default_value_t = false)]
    pub quiet: bool,

    /// Where the node keeps its identity and other data. Commands use the node
    /// that is running in this directory. [default: .cipherstream in the home
    /// directory]
    #[arg(long, global = true)]
    pub data_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Start a new peer node
    Start(StartOptions),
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
pub enum FolderCommands {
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

#[derive(Args)]
pub struct StartOptions {
    /// Port to listen on (0 picks a free one)
    #[arg(short, long, default_value_t = 8000)]
    pub port: u16,

    /// Stay off the public DHT. Other peers then need to be on the local
    /// network, or connected to by address.
    #[arg(long)]
    pub local_only: bool,

    /// Accept all files from this peer ID without asking (repeatable).
    /// Other files are refused unless a terminal or attached view can ask.
    #[arg(long, value_name = "PEER_ID")]
    pub accept_from: Vec<PeerId>,

    /// Accept all files from anybody without asking
    #[arg(long)]
    pub accept_all: bool,

    /// Where to store received files. [default: downloads in the data
    /// directory]
    #[arg(long, value_name = "DIR")]
    pub download_dir: Option<PathBuf>,

    /// Show peers and transfers, as "ui" does, rather than the log. The node
    /// stops when this is closed.
    #[arg(short, long)]
    pub interactive: bool,
}
