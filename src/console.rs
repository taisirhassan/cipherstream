//! Shows peers and transfers in the terminal, and asks about offered files.

use cipherstream::{
    Access, DomainResult,
    file_transfer::{
        Direction, Folder, FolderState, FoundFile, MAX_FOUND, OwnFile, Transfer, TransferState,
        Transfers,
    },
    infrastructure::network::PeerStatus,
};
use std::io::IsTerminal;
use std::time::Instant;
use tokio::sync::mpsc;

pub fn print_peers(peers: &[PeerStatus], all: bool) {
    let shown: Vec<_> = peers
        .iter()
        .filter(|peer| all || peer.cipherstream || peer.local)
        .collect();
    if shown.is_empty() {
        println!("No peers found yet");
    } else {
        println!("{:<52}  {:<13}  ADDRESS", "PEER ID", "STATUS");
    }
    for peer in &shown {
        // Unknown if the peer connected to us
        let address = peer.addresses.first().map_or("-", String::as_str);
        println!("{:<52}  {:<13}  {address}", peer.id, peer_state(peer));
    }
    let hidden = peers.len() - shown.len();
    if hidden > 0 {
        println!("Not shown: {hidden} peers not known to run CipherStream (use --all)");
    }
}

pub fn peer_state(peer: &PeerStatus) -> &'static str {
    match (peer.connected, peer.local) {
        (true, _) if peer.relayed => "via relay",
        (true, _) => "connected",
        (false, true) => "local network",
        (false, false) => "disconnected",
    }
}

pub fn print_transfers(transfers: &[Transfer]) {
    if transfers.is_empty() {
        println!("No transfers yet");
        return;
    }
    println!("{:>4}  {:>9}  {:>4}  FILE", "ID", "SIZE", "DONE");
    for transfer in transfers {
        let Transfer { id, name, peer, .. } = transfer;
        let size = format_size(transfer.size);
        let percent = percent(transfer);
        println!("{id:>4}  {size:>9}  {percent:>3}%  {name}");
        println!("{:23}{} {peer}", "", relation(transfer));
        println!("{:23}{}", "", describe(transfer));
        if transfer.direction == Direction::Receiving
            && let Some(path) = &transfer.path
        {
            println!("{:23}{}", "", path.display());
        }
    }
}

/// What the peer of a transfer has to do with it
pub fn relation(transfer: &Transfer) -> &'static str {
    match transfer.direction {
        Direction::Sending => "to",
        Direction::Receiving if transfer.sources.is_some() => "published by",
        Direction::Receiving => "from",
    }
}

pub fn print_shared(files: &[OwnFile]) {
    if files.is_empty() {
        println!("No files are shared");
        return;
    }
    println!("{:>9}  FILE", "SIZE");
    for file in files {
        println!("{:>9}  {}", format_size(file.size), file.name);
        println!("{:11}{}", "", file.file);
        println!("{:11}{}", "", file.path);
        println!("{:11}published by {}", "", file.publisher);
        println!("{:11}shared with {}", "", describe_access(&file.access));
        if !file.available {
            println!("{:11}changed or removed, so nobody can get it", "");
        }
    }
}

/// Whom something is shared with
pub fn describe_access(access: &Access) -> String {
    match access {
        Access::Everyone => "everybody".into(),
        Access::Only(peers) if peers.is_empty() => "nobody".into(),
        Access::Only(peers) => {
            let peers: Vec<_> = peers.iter().map(ToString::to_string).collect();
            peers.join(", ")
        }
    }
}

pub fn print_found(files: &[FoundFile]) {
    if files.is_empty() {
        println!("No files found");
        return;
    }
    println!("{:>9}  {:>5}  FILE", "SIZE", "PEERS");
    for file in files {
        let (size, peers) = (format_size(file.size), file.peers);
        println!("{size:>9}  {peers:>5}  {}", file.name);
        println!("{:18}{}", "", file.file);
        println!("{:18}published by {}", "", file.publisher);
    }
    if files.len() >= MAX_FOUND {
        println!("There can be more. To find them, search for a part of the name.");
    }
}

pub fn print_folders(folders: &[Folder]) {
    if folders.is_empty() {
        println!("No folders are shared or synced");
        return;
    }
    println!("{:>9}  {:>6}  FOLDER", "SIZE", "FILES");
    for folder in folders {
        let (size, files) = (format_size(folder.size), folder.files);
        println!("{size:>9}  {files:>6}  {}", folder.name);
        for line in describe_folder(folder) {
            println!("{:19}{line}", "");
        }
    }
}

/// Where a folder is, and what is to know about it
fn describe_folder(folder: &Folder) -> Vec<String> {
    let mut lines = vec![folder.path.clone()];
    lines.extend(folder.peer.as_ref().map(|peer| format!("shared by {peer}")));
    let access = folder.access.as_ref().map(describe_access);
    lines.extend(access.map(|access| format!("shared with {access}")));
    lines.push(match (&folder.state, &folder.peer) {
        (FolderState::Checking, _) => "looking at the files".into(),
        (FolderState::Syncing, _) => {
            let percent = percent_of(folder.done, folder.size);
            let missing = count_files(folder.missing);
            format!("{percent}% done, {missing} left to get")
        }
        (FolderState::Ready, None) => "shared".into(),
        (FolderState::Ready, Some(_)) => "up to date".into(),
        (FolderState::Failed(error), _) => format!("not up to date, trying again: {error}"),
    });
    if folder.kept > 0 {
        let kept = count_files(folder.kept);
        lines.push(format!("{kept} not copied, to keep what you have there"));
    }
    if folder.skipped > 0 {
        let skipped = count_files(folder.skipped);
        lines.push(format!(
            "{skipped} left out, because of errors or their names"
        ));
    }
    lines
}

fn count_files(count: usize) -> String {
    match count {
        1 => "1 file".into(),
        count => format!("{count} files"),
    }
}

fn percent_of(done: u64, size: u64) -> u64 {
    match size {
        0 => 0,
        size => (u128::from(done) * 100 / u128::from(size)) as u64,
    }
}

/// What a transfer is doing, or how it ended
pub fn describe(transfer: &Transfer) -> String {
    let sending = transfer.direction == Direction::Sending;
    match (&transfer.state, transfer.sources) {
        (TransferState::Active, Some(1)) => return "receiving from 1 peer".into(),
        (TransferState::Active, Some(count)) => return format!("receiving from {count} peers"),
        (TransferState::Interrupted, Some(_)) => return "interrupted, looking for peers".into(),
        _ => {}
    }
    match &transfer.state {
        TransferState::Preparing => "preparing".into(),
        TransferState::Asking => format!(
            "waiting for your answer: cipherstream accept {0}, or refuse {0}",
            transfer.id
        ),
        TransferState::Waiting if sending => "waiting for the receiver".into(),
        TransferState::Waiting => "waiting".into(),
        TransferState::Active if sending => "sending".into(),
        TransferState::Active => "receiving".into(),
        TransferState::Interrupted if sending => "interrupted, trying again".into(),
        TransferState::Interrupted => "interrupted, waiting for the sender".into(),
        TransferState::Done => "done".into(),
        TransferState::Refused(reason) => format!("refused: {reason}"),
        TransferState::Failed(reason) => format!("failed: {reason}"),
        TransferState::Cancelled => "cancelled".into(),
    }
}

pub fn percent(transfer: &Transfer) -> u64 {
    match transfer.size {
        // Also a file that is empty is not there until it is
        0 if transfer.state == TransferState::Done => 100,
        size => percent_of(transfer.done, size),
    }
}

/// Format a number of bytes with three digits, as in "1.23 MB"
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let (mut size, mut unit) = (bytes as f64, 0);
    // From here on it would be rounded to 1000
    while size >= 999.5 && unit + 1 < UNITS.len() {
        size /= 1000.0;
        unit += 1;
    }
    let digits = match size {
        _ if unit == 0 => 0,
        ..9.995 => 2,
        ..99.95 => 1,
        _ => 0,
    };
    format!("{size:.digits$} {}", UNITS[unit])
}

/// Shows the progress of a transfer on standard error: on a line that is
/// updated if that is a terminal, and otherwise a line for each new state
pub struct Progress {
    terminal: bool,
    /// What the transfer did last, since when, and how far it was then
    last: Option<(TransferState, Instant, u64)>,
}

impl Progress {
    pub fn new() -> Self {
        Self {
            terminal: std::io::stderr().is_terminal(),
            last: None,
        }
    }

    pub fn show(&mut self, transfer: &Transfer) {
        let last = self.last.take();
        let (state, since, before) = last
            .filter(|(state, ..)| *state == transfer.state)
            .unwrap_or_else(|| {
                if !self.terminal && !transfer.state.has_ended() {
                    eprintln!("{}: {}", transfer.name, describe(transfer));
                }
                (transfer.state.clone(), Instant::now(), transfer.done)
            });
        if self.terminal {
            let seconds = since.elapsed().as_secs_f64();
            let bytes = transfer.done.saturating_sub(before);
            let speed = (transfer.state == TransferState::Active && seconds > 0.5)
                .then(|| format!("  {}/s", format_size((bytes as f64 / seconds) as u64)));
            // Return to the start of the line and clear it
            eprint!(
                "\r\x1b[K{:>3}%  {}  {}{}",
                percent(transfer),
                format_size(transfer.size),
                describe(transfer),
                speed.unwrap_or_default(),
            );
        }
        self.last = Some((state, since, before));
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if self.terminal && self.last.is_some() {
            eprint!("\r\x1b[K");
        }
    }
}

/// Report how sending or getting a file has ended
pub fn report_end(transfer: &Transfer) -> DomainResult<()> {
    let Transfer { name, peer, .. } = transfer;
    let size = format_size(transfer.size);
    let sending = transfer.direction == Direction::Sending;
    match &transfer.state {
        TransferState::Done if sending => println!("Sent {name} ({size}) to {peer}"),
        TransferState::Done => {
            println!("Received {name} ({size}), published by {peer}");
            if let Some(path) = &transfer.path {
                println!("{}", path.display());
            }
        }
        TransferState::Refused(reason) => {
            return Err(format!("The receiver refused {name}: {reason}").into());
        }
        TransferState::Failed(reason) => {
            let action = if sending { "send" } else { "get" };
            let error = format!("Failed to {action} {name}: {reason}");
            return Err(match &transfer.path {
                // It was received, but could not be shared
                Some(path) if !sending => format!("{error}\n{}", path.display()).into(),
                _ => error.into(),
            });
        }
        _ => return Err(format!("The transfer of {name} was cancelled").into()),
    }
    Ok(())
}

/// Whether there is somebody to ask
pub fn can_ask() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Ask the user about each file that we are offered. This does not end.
///
/// The answers contain the ID of the transfer, as another question can come up
/// while the user is typing.
pub async fn ask_about_files(transfers: &Transfers) {
    let mut lines = read_lines();
    let mut changes = transfers.changes();
    // IDs only get larger
    let mut last_asked = 0;
    loop {
        changes.borrow_and_update();
        for transfer in transfers.list() {
            let Transfer { id, name, peer, .. } = &transfer;
            if transfer.state != TransferState::Asking || *id <= last_asked {
                continue;
            }
            last_asked = *id;
            let size = format_size(transfer.size);
            eprintln!("\n{peer}\nwants to send you {name} ({size}).");
            eprintln!("To accept it, type: y {id}\nTo refuse it, type: n {id}");
        }

        tokio::select! {
            changed = changes.changed() => if changed.is_err() {
                return std::future::pending().await;
            },
            line = lines.recv() => {
                let Some(line) = line else {
                    eprintln!("\nTo answer from another terminal, use: cipherstream transfers");
                    return std::future::pending().await;
                };
                if line.trim().is_empty() || last_asked == 0 {
                    continue;
                }
                let Some((accept, id)) = parse_answer(&line) else {
                    eprintln!("Please answer with y or n and the number, as in: y {last_asked}");
                    continue;
                };
                match transfers.answer(id, accept) {
                    Ok(()) if accept => eprintln!("Accepted transfer {id}"),
                    Ok(()) => eprintln!("Refused transfer {id}"),
                    // The sender went away, or it was answered elsewhere
                    Err(e) => eprintln!("{e}"),
                }
            }
        }
    }
}

/// Whether to accept a file, and the ID of its transfer
fn parse_answer(line: &str) -> Option<(bool, u64)> {
    let (answer, id) = line.trim().split_once(char::is_whitespace)?;
    let accept = match answer.to_lowercase().as_str() {
        "y" | "yes" => true,
        "n" | "no" => false,
        _ => return None,
    };
    Some((accept, id.trim_start().parse().ok()?))
}

/// Read lines from the terminal until it is closed.
///
/// This uses a thread of our own, as the program does not end before those of
/// tokio do, which would be after the next line.
fn read_lines() -> mpsc::UnboundedReceiver<String> {
    // Otherwise reading suspends the whole node if it runs in the background
    #[cfg(unix)]
    // SAFETY: this only changes how a signal is handled that nothing else uses
    unsafe {
        libc::signal(libc::SIGTTIN, libc::SIG_IGN);
    }

    let (sender, receiver) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_say_what_they_are_about() {
        assert_eq!(parse_answer("y 12"), Some((true, 12)));
        assert_eq!(parse_answer("  No   3 "), Some((false, 3)));
        for line in [
            "", "y", "12", "y12", "y twelve", "y 1 2", "maybe 12", "y -1",
        ] {
            assert_eq!(parse_answer(line), None, "{line}");
        }
    }

    #[test]
    fn folders_tell_what_is_missing() {
        let mut folder = Folder {
            name: "notes".into(),
            path: "/notes".into(),
            peer: Some("peer".into()),
            access: None,
            files: 4,
            size: 8,
            missing: 1,
            done: 2,
            kept: 0,
            skipped: 0,
            state: FolderState::Syncing,
        };
        let lines = describe_folder(&folder);
        assert_eq!(
            lines,
            ["/notes", "shared by peer", "25% done, 1 file left to get"]
        );
        (folder.kept, folder.skipped) = (2, 1);
        folder.state = FolderState::Ready;
        let lines = describe_folder(&folder);
        assert_eq!(lines[2], "up to date");
        assert!(lines[3].starts_with("2 files not copied"));
        assert!(lines[4].starts_with("1 file left out"));

        folder.peer = None;
        folder.access = Some(Access::Everyone);
        let lines = describe_folder(&folder);
        assert_eq!(lines[1..3], ["shared with everybody", "shared"]);
    }

    #[test]
    fn sizes_have_three_digits() {
        for (bytes, expected) in [
            (0, "0 B"),
            (999, "999 B"),
            (1000, "1.00 kB"),
            (9_994, "9.99 kB"),
            (9_996, "10.0 kB"),
            (99_940, "99.9 kB"),
            (99_960, "100 kB"),
            (999_499, "999 kB"),
            (999_500, "1.00 MB"),
            (1_099_511_627_776, "1.10 TB"),
        ] {
            assert_eq!(format_size(bytes), expected);
        }
    }
}
