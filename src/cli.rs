//! The commands and their options. The comments are what `--help` shows.

use clap::{Args, Parser, Subcommand};
use libp2p::PeerId;
use std::path::PathBuf;

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
pub struct Cli {
    /// Reduce console logging noise (overrides env log level to warnings)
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
    /// Other files are refused if there is no terminal to ask in.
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
