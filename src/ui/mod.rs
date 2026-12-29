//! The interactive mode: a live view of a running node that the user can act in.

mod app;
mod view;

use app::{Action, App, Outcome};
use cipherstream::{control, core::traits::DomainResult};
use ratatui::{
    DefaultTerminal,
    crossterm::{
        event::{self, DisableBracketedPaste, EnableBracketedPaste, Event},
        execute,
    },
};
use std::io::{self, IsTerminal, stdin, stdout};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::time::{Duration, Instant};
use std::{panic, thread};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

/// Fail if there is no terminal to run in
pub fn check_terminal() -> DomainResult<()> {
    if stdin().is_terminal() && stdout().is_terminal() {
        Ok(())
    } else {
        Err("The interactive mode needs a terminal".into())
    }
}

/// Show the node that is running in `dir` until the user quits. `owns_node` tells
/// whether the node stops after that.
pub async fn run(dir: &Path, owns_node: bool) -> DomainResult<()> {
    check_terminal()?;
    let (sender, mut snapshots) = watch::channel(None);
    let mut watching = pin!(control::watch(dir, |snapshot| {
        sender.send_replace(Some(snapshot));
    }));
    // Before the terminal is changed, so that an error can be read
    let mut app = loop {
        tokio::select! {
            error = &mut watching => return Err(error),
            _ = snapshots.changed() => {}
        }
        if let Some(snapshot) = snapshots.borrow_and_update().clone() {
            break App::new(snapshot, owns_node, Instant::now());
        }
    };

    // Dropped after everything else in here
    let (mut screen, mut terminal) = Screen::open()?;
    let mut input = read_input();
    let mut actions = JoinSet::new();
    let mut seconds = tokio::time::interval(Duration::from_secs(1));
    loop {
        terminal.draw(|frame| view::draw(frame, &app))?;
        tokio::select! {
            biased;
            _ = screen.panic.changed() => return Err("Something went wrong, see above".into()),
            event = input.recv() => match app.handle(event.ok_or("The terminal was closed")?) {
                Some(Action::Quit) => return Ok(()),
                Some(action) => {
                    actions.spawn(perform(dir.to_path_buf(), action));
                }
                None => {}
            },
            Some(result) = actions.join_next() => app.finish(result?),
            error = &mut watching => return Err(error),
            _ = seconds.tick() => app.update_speeds(Instant::now()),
            _ = snapshots.changed() => {
                if let Some(snapshot) = snapshots.borrow_and_update().clone() {
                    app.update(snapshot, Instant::now());
                }
            }
        }
    }
}

/// The terminal is as it was before once this is dropped
struct Screen {
    /// What a panic somewhere else in the program has to say. It can only be read
    /// once the terminal is restored.
    panic: watch::Receiver<Option<String>>,
}

impl Screen {
    /// Call this on the thread that draws, which is also the one to close it
    fn open() -> io::Result<(Self, DefaultTerminal)> {
        let (sender, panic) = watch::channel(None);
        let screen = Self { panic };
        let terminal = ratatui::try_init()?;
        // Otherwise a pasted text would be taken for a lot of keys
        execute!(stdout(), EnableBracketedPaste)?;

        // Ratatui restores the terminal on any panic, but if it is not on this
        // thread, then this one could be drawing
        let restore_and_report = panic::take_hook();
        let this_thread = thread::current().id();
        panic::set_hook(Box::new(move |info| {
            if thread::current().id() == this_thread || sender.is_closed() {
                restore_and_report(info);
            } else {
                sender.send_replace(Some(info.to_string()));
            }
        }));
        Ok((screen, terminal))
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(stdout(), DisableBracketedPaste);
        ratatui::restore();
        if let Some(panic) = &*self.panic.borrow() {
            eprintln!("{panic}");
        }
    }
}

/// Read keys until the terminal is closed. Like [`crate::console`], this uses a
/// thread that does not keep the program from ending.
fn read_input() -> mpsc::UnboundedReceiver<Event> {
    let (sender, receiver) = mpsc::unbounded_channel();
    thread::spawn(move || {
        while let Ok(event) = event::read() {
            if sender.send(event).is_err() {
                return;
            }
        }
    });
    receiver
}

/// Do what the user wants
async fn perform(dir: PathBuf, action: Action) -> DomainResult<Outcome> {
    let mut started = None;
    let text = match action {
        Action::Answer { id, accept } => {
            control::answer_offer(&dir, id, accept).await?;
            let answer = if accept { "Accepted" } else { "Refused" };
            format!("{answer} transfer {id}")
        }
        Action::Cancel(id) => {
            control::cancel_transfer(&dir, id).await?;
            format!("Cancelled transfer {id}")
        }
        Action::Connect(peer) => {
            let peer = control::connect(&dir, peer).await?;
            format!("Connected to {peer}")
        }
        Action::Send { path, peer } => {
            // The node runs in another directory
            let path = std::path::absolute(path)?;
            let id = control::start_sending(&dir, path, peer).await?;
            started = Some(id);
            format!("Started transfer {id}")
        }
        Action::Quit => unreachable!("handled by the caller"),
    };
    Ok(Outcome { text, started })
}
