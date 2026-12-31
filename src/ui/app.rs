//! What the interactive mode shows, and what its keys do.

use cipherstream::{
    DomainResult,
    control::Snapshot,
    file_transfer::{Transfer, TransferState},
    infrastructure::network::PeerStatus,
};
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Over how much time to measure the speed of a transfer, at least
const SPEED_INTERVAL: Duration = Duration::from_secs(1);

/// More than any path or address needs
const MAX_INPUT: usize = 8192;

/// Something to do outside of the interactive mode
#[derive(Debug, PartialEq)]
pub enum Action {
    Answer { id: u64, accept: bool },
    Cancel(u64),
    Connect(String),
    Send { path: PathBuf, peer: String },
    Quit,
}

/// What came out of an action
#[derive(Default)]
pub struct Outcome {
    pub text: String,
    /// The ID of a new transfer
    pub started: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Focus {
    Peers,
    Transfers,
}

/// Asks the user for something
#[derive(Debug, PartialEq)]
pub struct Prompt {
    pub question: Question,
    pub input: String,
}

#[derive(Debug, PartialEq)]
pub enum Question {
    /// Which peer to connect to
    Connect,
    /// Which file to send to this peer
    Send { peer: String },
    /// Whether to cancel this transfer
    Cancel { id: u64, name: String },
    /// Whether to quit even though something is still going on
    Quit,
}

impl Question {
    /// Whether the answer is a text, rather than yes or no
    pub fn wants_text(&self) -> bool {
        matches!(self, Self::Connect | Self::Send { .. })
    }
}

pub struct Message {
    pub text: String,
    pub is_error: bool,
}

/// How far a transfer was at some time, and how fast it was before that
struct Speed {
    since: Instant,
    done: u64,
    bytes_per_second: Option<u64>,
}

pub struct App {
    snapshot: Snapshot,
    /// Quitting stops the node
    pub owns_node: bool,
    pub focus: Focus,
    /// These stay the same even if others come and go. Otherwise a key could affect
    /// something else than what the user has looked at.
    selected_peer: Option<String>,
    selected_transfer: Option<u64>,
    /// Include those that do not run CipherStream
    pub all_peers: bool,
    /// Show the details in place of the tables, as they can be long
    pub only_details: bool,
    pub prompt: Option<Prompt>,
    pub message: Option<Message>,
    speeds: HashMap<u64, Speed>,
    /// How many actions have not ended yet
    pending: usize,
    /// The last transfer that we have started, which can be missing in the snapshot
    last_started: u64,
}

impl App {
    pub fn new(snapshot: Snapshot, owns_node: bool, now: Instant) -> Self {
        let mut app = Self {
            snapshot: Snapshot {
                node: snapshot.node.clone(),
                peers: Vec::new(),
                transfers: Vec::new(),
            },
            owns_node,
            focus: Focus::Peers,
            selected_peer: None,
            selected_transfer: None,
            all_peers: false,
            only_details: false,
            prompt: None,
            message: None,
            speeds: HashMap::new(),
            pending: 0,
            last_started: 0,
        };
        app.update(snapshot, now);
        app
    }

    /// Show the state that the node is in now
    pub fn update(&mut self, snapshot: Snapshot, now: Instant) {
        let (had_peers, had_transfers) = (!self.peers().is_empty(), !self.transfers().is_empty());
        self.snapshot = snapshot;
        self.update_speeds(now);
        self.update_selection(had_peers, had_transfers);
    }

    /// Select something once there is something. Whatever takes the place of a
    /// selected one that is gone is not selected, as the user may be about to press
    /// a key.
    fn update_selection(&mut self, had_peers: bool, had_transfers: bool) {
        let peers = self.peers();
        let selected = |id: &String| peers.iter().any(|peer| peer.id == *id);
        let first = peers.first().filter(|_| !had_peers);
        let peer = self.selected_peer.clone().filter(selected);
        self.selected_peer = peer.or(first.map(|peer| peer.id.clone()));

        let transfers = self.transfers();
        let selected = |id: &u64| transfers.iter().any(|transfer| transfer.id == *id);
        let first = transfers.first().filter(|_| !had_transfers);
        let transfer = self.selected_transfer.filter(selected);
        self.selected_transfer = transfer.or(first.map(|transfer| transfer.id));
    }

    /// Measure speeds again. This is needed even if there are no changes, as a
    /// transfer that is stuck does not have any.
    pub fn update_speeds(&mut self, now: Instant) {
        let mut speeds = HashMap::new();
        for transfer in &self.snapshot.transfers {
            if transfer.state != TransferState::Active {
                continue;
            }
            let mut speed = self.speeds.remove(&transfer.id).unwrap_or(Speed {
                since: now,
                done: transfer.done,
                bytes_per_second: None,
            });
            let time = now.duration_since(speed.since);
            if time >= SPEED_INTERVAL {
                let bytes = transfer.done.saturating_sub(speed.done);
                speed = Speed {
                    since: now,
                    done: transfer.done,
                    bytes_per_second: Some((bytes as f64 / time.as_secs_f64()) as u64),
                };
            }
            speeds.insert(transfer.id, speed);
        }
        self.speeds = speeds;
    }

    pub fn peer_id(&self) -> &str {
        &self.snapshot.node.peer_id
    }

    pub fn addresses(&self) -> &[String] {
        &self.snapshot.node.addresses
    }

    /// Those that are shown, with the ones that files can be sent to first
    pub fn peers(&self) -> Vec<&PeerStatus> {
        let mut peers: Vec<_> = self
            .snapshot
            .peers
            .iter()
            .filter(|peer| self.all_peers || peer.cipherstream || peer.local)
            .collect();
        peers.sort_by_key(|peer| (!peer.cipherstream, !peer.local, !peer.connected));
        peers
    }

    pub fn hidden_peers(&self) -> usize {
        self.snapshot.peers.len() - self.peers().len()
    }

    /// The most recent one first
    pub fn transfers(&self) -> Vec<&Transfer> {
        self.snapshot.transfers.iter().rev().collect()
    }

    /// How many files wait for the user to accept them
    pub fn questions(&self) -> usize {
        let transfers = self.snapshot.transfers.iter();
        transfers
            .filter(|t| t.state == TransferState::Asking)
            .count()
    }

    pub fn selected_peer(&self) -> Option<&PeerStatus> {
        let id = self.selected_peer.as_ref()?;
        self.snapshot.peers.iter().find(|peer| peer.id == *id)
    }

    pub fn selected_transfer(&self) -> Option<&Transfer> {
        let id = self.selected_transfer?;
        self.snapshot.transfers.iter().find(|t| t.id == id)
    }

    /// Bytes per second, for transfers that run for long enough to tell
    pub fn speed(&self, id: u64) -> Option<u64> {
        self.speeds.get(&id)?.bytes_per_second
    }

    /// An action that [`Self::handle`] has returned has ended
    pub fn finish(&mut self, result: DomainResult<Outcome>) {
        self.pending = self.pending.saturating_sub(1);
        if let Ok(outcome) = &result {
            self.last_started = self.last_started.max(outcome.started.unwrap_or(0));
        }
        self.report(result.map(|outcome| outcome.text));
    }

    fn report(&mut self, result: DomainResult<String>) {
        self.message = Some(match result {
            Ok(text) => Message {
                text,
                is_error: false,
            },
            Err(e) => Message {
                text: e.to_string(),
                is_error: true,
            },
        });
    }

    /// Returns what to do about an event. Tell [`Self::finish`] when that has ended.
    pub fn handle(&mut self, event: Event) -> Option<Action> {
        match event {
            // Some terminals also tell when a key is released
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let action = self.press(key)?;
                self.pending += 1;
                Some(action)
            }
            Event::Paste(text) => {
                if let Some(prompt) = &mut self.prompt
                    && prompt.question.wants_text()
                {
                    let line = text.trim_start().lines().next().unwrap_or_default();
                    let space = MAX_INPUT.saturating_sub(prompt.input.len());
                    let visible = line.chars().filter(|c| !c.is_control());
                    prompt.input.extend(visible.take(space));
                }
                None
            }
            _ => None,
        }
    }

    fn press(&mut self, key: KeyEvent) -> Option<Action> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let prompt = self.prompt.take();
        if control && key.code == KeyCode::Char('c') {
            // Pressing it again confirms it
            if prompt.is_some_and(|prompt| prompt.question == Question::Quit) {
                return Some(Action::Quit);
            }
            return self.quit();
        }
        if let Some(prompt) = prompt {
            return self.press_in_prompt(prompt, key.code, control);
        }
        if control {
            return None;
        }

        self.message = None;
        match key.code {
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                self.focus = match self.focus {
                    Focus::Peers => Focus::Transfers,
                    Focus::Transfers => Focus::Peers,
                };
            }
            KeyCode::Up | KeyCode::Char('k') => self.select(|index| index.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => self.select(|index| index + 1),
            KeyCode::Home => self.select(|_| 0),
            KeyCode::End => self.select(|_| usize::MAX),
            KeyCode::Enter => self.only_details = !self.only_details,
            KeyCode::Esc => self.only_details = false,
            KeyCode::Char('p') => {
                let had_peers = !self.peers().is_empty();
                self.all_peers = !self.all_peers;
                self.update_selection(had_peers, true);
            }
            KeyCode::Char('a') => return self.answer(true),
            KeyCode::Char('r') => return self.answer(false),
            KeyCode::Char('c') => self.ask_to_cancel(),
            KeyCode::Char('s') => match self.selected_peer() {
                Some(peer) if self.focus == Focus::Peers => {
                    let peer = peer.id.clone();
                    self.ask(Question::Send { peer });
                }
                _ => {
                    let hint = "Select a peer first (Tab, then the arrow keys)";
                    self.report(Err(hint.into()));
                }
            },
            KeyCode::Char('o') => self.ask(Question::Connect),
            KeyCode::Char('q') => return self.quit(),
            _ => {}
        }
        None
    }

    /// Quit, or ask first if that would interrupt something
    fn quit(&mut self) -> Option<Action> {
        let transfers = &self.snapshot.transfers;
        let is_running = transfers.iter().any(|t| !t.state.has_ended())
            || transfers.last().map_or(0, |t| t.id) < self.last_started;
        if self.pending == 0 && !(self.owns_node && is_running) {
            return Some(Action::Quit);
        }
        self.ask(Question::Quit);
        None
    }

    fn press_in_prompt(
        &mut self,
        mut prompt: Prompt,
        key: KeyCode,
        control: bool,
    ) -> Option<Action> {
        if !prompt.question.wants_text() {
            // Every other key means no
            let yes = matches!(key, KeyCode::Char('y' | 'Y')) && !control;
            return match prompt.question {
                Question::Cancel { id, .. } if yes => Some(Action::Cancel(id)),
                Question::Quit if yes => Some(Action::Quit),
                _ => None,
            };
        }
        match key {
            KeyCode::Esc => return None,
            KeyCode::Enter if !prompt.input.trim().is_empty() => {
                return match prompt.question {
                    Question::Connect => {
                        let peer = prompt.input.trim().to_string();
                        self.report(Ok(format!("Connecting to {peer}...")));
                        Some(Action::Connect(peer))
                    }
                    Question::Send { peer } => {
                        self.report(Ok(format!("Connecting to {peer}...")));
                        let path = file_path(&prompt.input);
                        Some(Action::Send { path, peer })
                    }
                    Question::Cancel { .. } | Question::Quit => None,
                };
            }
            KeyCode::Backspace => {
                prompt.input.pop();
            }
            KeyCode::Char('u') if control => prompt.input.clear(),
            KeyCode::Char(c) if !control && prompt.input.len() < MAX_INPUT => {
                prompt.input.push(c);
            }
            _ => {}
        }
        self.prompt = Some(prompt);
        None
    }

    fn ask(&mut self, question: Question) {
        self.prompt = Some(Prompt {
            question,
            input: String::new(),
        });
    }

    /// Move the selection in the list that has the focus
    fn select(&mut self, to: impl Fn(usize) -> usize) {
        let next = |selected: Option<usize>, count: usize| {
            // Without a selection, this starts right before the first one
            let next = selected.map_or_else(|| to(0).saturating_sub(1), &to);
            next.min(count.saturating_sub(1))
        };
        match self.focus {
            Focus::Peers => {
                let peers = self.peers();
                let selected = self.selected_peer.as_ref();
                let index = peers.iter().position(|peer| Some(&peer.id) == selected);
                let peer = peers.get(next(index, peers.len()));
                self.selected_peer = peer.map(|peer| peer.id.clone());
            }
            Focus::Transfers => {
                let transfers = self.transfers();
                let selected = self.selected_transfer;
                let index = transfers.iter().position(|t| Some(t.id) == selected);
                let transfer = transfers.get(next(index, transfers.len()));
                self.selected_transfer = transfer.map(|transfer| transfer.id);
            }
        }
    }

    /// The transfer that a key is about, which has to be one that the user sees the
    /// details of
    fn chosen_transfer(&mut self) -> Option<Transfer> {
        let transfer = self.selected_transfer().cloned();
        if self.focus != Focus::Transfers || transfer.is_none() {
            self.report(Err(
                "Select a transfer first (Tab, then the arrow keys)".into()
            ));
            return None;
        }
        transfer
    }

    fn answer(&mut self, accept: bool) -> Option<Action> {
        let Transfer { id, state, .. } = self.chosen_transfer()?;
        if state != TransferState::Asking {
            self.report(Err(
                format!("Transfer {id} is not waiting for an answer").into()
            ));
            return None;
        }
        Some(Action::Answer { id, accept })
    }

    fn ask_to_cancel(&mut self) {
        let Some(Transfer {
            id, name, state, ..
        }) = self.chosen_transfer()
        else {
            return;
        };
        if state.has_ended() {
            self.report(Err(format!("Transfer {id} has already ended").into()));
        } else {
            self.ask(Question::Cancel { id, name });
        }
    }
}

/// What the user means by a path, which no shell has looked at. Terminals insert
/// files that are dropped on them in the way that a shell needs them.
///
/// This does not depend on which files exist. Otherwise a file that has just been
/// removed could turn into another one with almost the same name.
fn file_path(input: &str) -> PathBuf {
    // Without the end of a quote, it is most likely an apostrophe
    shell_path(input).unwrap_or_else(|| input.into())
}

/// The path that a shell takes the input for, except that spaces between words and
/// apostrophes do not have to be quoted. Returns nothing if a quote does not end.
fn shell_path(input: &str) -> Option<PathBuf> {
    // On Windows this separates directories
    let escape = |c| c == '\\' && !cfg!(windows);
    let input = input.trim_start();
    // Terminals quote all of a path or nothing. Elsewhere it is an apostrophe.
    let is_quoted = input.starts_with(['\'', '"']);
    let mut path = String::new();
    // Only belong to the path if something else follows
    let mut spaces = String::new();
    let mut quote = None;
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        match quote {
            None if c.is_whitespace() => {
                spaces.push(c);
                continue;
            }
            None => path.push_str(&std::mem::take(&mut spaces)),
            Some(_) => {}
        }
        match quote {
            None if is_quoted && matches!(c, '\'' | '"') => quote = Some(c),
            None if escape(c) => path.push(chars.next()?),
            Some(end) if c == end => quote = None,
            Some('"') if escape(c) => {
                let next = chars.next()?;
                if !matches!(next, '"' | '\\' | '$' | '`') {
                    path.push(c);
                }
                path.push(next);
            }
            _ => path.push(c),
        }
    }
    if quote.is_some() {
        return None;
    }
    // Not if it is quoted
    let in_home = path.strip_prefix("~/").filter(|_| input.starts_with("~/"));
    Some(match in_home.zip(std::env::home_dir()) {
        // Joining it with something that starts with `/` would forget the home
        Some((path, home)) => home.join(path.trim_start_matches(std::path::is_separator)),
        None => path.into(),
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use cipherstream::file_transfer::Direction;
    use cipherstream::infrastructure::network::NodeStatus;
    use std::path::Path;

    pub fn peer(id: &str, cipherstream: bool) -> PeerStatus {
        PeerStatus {
            id: id.into(),
            addresses: vec!["/ip4/192.0.2.1/tcp/8000".into()],
            connected: true,
            relayed: false,
            local: false,
            cipherstream,
        }
    }

    pub fn transfer(id: u64, state: TransferState) -> Transfer {
        Transfer {
            id,
            direction: Direction::Receiving,
            peer: "peer-1".into(),
            sources: None,
            name: format!("file-{id}.txt"),
            size: 1000,
            done: 0,
            state,
            path: None,
        }
    }

    pub fn snapshot(peers: Vec<PeerStatus>, transfers: Vec<Transfer>) -> Snapshot {
        Snapshot {
            node: NodeStatus {
                peer_id: "our-id".into(),
                addresses: vec!["/ip4/192.0.2.7/tcp/8000/p2p/our-id".into()],
            },
            peers,
            transfers,
        }
    }

    pub fn app(peers: Vec<PeerStatus>, transfers: Vec<Transfer>) -> App {
        App::new(snapshot(peers, transfers), false, Instant::now())
    }

    pub fn press(app: &mut App, key: KeyCode) -> Option<Action> {
        app.handle(Event::Key(key.into()))
    }

    fn enter(app: &mut App, text: &str) -> Option<Action> {
        for c in text.chars() {
            assert_eq!(press(app, KeyCode::Char(c)), None);
        }
        press(app, KeyCode::Enter)
    }

    fn message(app: &App) -> &str {
        app.message.as_ref().map_or("", |message| &message.text)
    }

    #[test]
    fn keys_affect_what_was_selected() {
        let asking = |id| transfer(id, TransferState::Asking);
        let mut app = app(vec![], vec![asking(1), asking(2)]);
        // Not before the user sees which one this is about
        assert_eq!(press(&mut app, KeyCode::Char('a')), None);
        assert!(message(&app).contains("Select a transfer"));

        press(&mut app, KeyCode::Tab);
        assert_eq!(app.selected_transfer().unwrap().id, 2);
        // Another one appears in its place
        app.update(
            snapshot(vec![], vec![asking(1), asking(2), asking(3)]),
            Instant::now(),
        );
        let answer = press(&mut app, KeyCode::Char('a'));
        let accept = true;
        assert_eq!(answer, Some(Action::Answer { id: 2, accept }));
        press(&mut app, KeyCode::Down);
        let answer = press(&mut app, KeyCode::Char('r'));
        let accept = false;
        assert_eq!(answer, Some(Action::Answer { id: 1, accept }));

        // The selected one is gone
        for (key, id) in [
            (KeyCode::Up, 3),
            (KeyCode::Down, 3),
            (KeyCode::Home, 3),
            (KeyCode::End, 2),
        ] {
            app.selected_transfer = Some(1);
            app.update(snapshot(vec![], vec![asking(2), asking(3)]), Instant::now());
            assert_eq!(press(&mut app, KeyCode::Char('a')), None);
            press(&mut app, key);
            assert_eq!(app.selected_transfer().unwrap().id, id);
        }
    }

    #[test]
    fn only_what_is_possible_is_done() {
        let transfers = vec![
            transfer(1, TransferState::Done),
            transfer(2, TransferState::Active),
        ];
        let mut app = app(vec![], transfers);
        press(&mut app, KeyCode::Tab);
        assert_eq!(press(&mut app, KeyCode::Char('a')), None);
        assert!(message(&app).contains("not waiting for an answer"));

        press(&mut app, KeyCode::Char('c'));
        assert_eq!(press(&mut app, KeyCode::Char('n')), None);
        assert!(app.prompt.is_none());
        press(&mut app, KeyCode::Char('c'));
        assert_eq!(press(&mut app, KeyCode::Char('y')), Some(Action::Cancel(2)));

        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Char('c'));
        assert!(app.prompt.is_none());
        assert!(message(&app).contains("already ended"));

        // A peer is selected as well, but the user is looking at something else
        app.update(
            snapshot(
                vec![peer("a", true)],
                vec![transfer(1, TransferState::Done)],
            ),
            Instant::now(),
        );
        assert!(app.selected_peer().is_some());
        press(&mut app, KeyCode::Char('s'));
        assert!(app.prompt.is_none());
        assert!(message(&app).contains("Select a peer"));
    }

    #[test]
    fn files_are_sent_to_the_selected_peer() {
        let peers = vec![peer("a", true), peer("b", true), peer("dht", false)];
        let mut app = app(peers, vec![]);
        assert_eq!((app.peers().len(), app.hidden_peers()), (2, 1));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('s'));
        // The peer does not change while the user is typing
        app.update(snapshot(vec![peer("a", true)], vec![]), Instant::now());
        app.handle(Event::Paste("/x/My\\ File.txt \nmore".into()));
        let action = press(&mut app, KeyCode::Enter);
        let path = PathBuf::from(if cfg!(windows) {
            "/x/My\\ File.txt"
        } else {
            "/x/My File.txt"
        });
        let peer = "b".to_string();
        assert_eq!(action, Some(Action::Send { path, peer }));

        press(&mut app, KeyCode::Char('o'));
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        let action = enter(&mut app, "qa");
        assert_eq!(action, Some(Action::Connect("qa".into())));
        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('x'));
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert!(app.prompt.is_none());

        press(&mut app, KeyCode::Char('p'));
        assert_eq!((app.peers().len(), app.hidden_peers()), (1, 0));
    }

    #[test]
    fn a_node_is_not_stopped_by_accident() {
        let running = || vec![transfer(1, TransferState::Active)];
        let mut app = app(vec![], running());
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));

        app.owns_node = true;
        assert_eq!(press(&mut app, KeyCode::Char('q')), None);
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        press(&mut app, KeyCode::Char('q'));
        assert_eq!(press(&mut app, KeyCode::Char('y')), Some(Action::Quit));

        app = super::tests::app(vec![], running());
        app.owns_node = true;
        let control_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.handle(Event::Key(control_c)), None);
        assert_eq!(app.handle(Event::Key(control_c)), Some(Action::Quit));

        app = super::tests::app(vec![], vec![]);
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
    }

    #[test]
    fn quitting_does_not_drop_actions_silently() {
        for owns_node in [false, true] {
            let mut app = app(vec![peer("a", true)], vec![]);
            app.owns_node = owns_node;
            press(&mut app, KeyCode::Char('s'));
            assert!(enter(&mut app, "x").is_some());
            assert_eq!(press(&mut app, KeyCode::Char('q')), None);
            assert_eq!(press(&mut app, KeyCode::Esc), None);

            // The node did not have the time to show it yet
            app.finish(Ok(Outcome {
                started: Some(1),
                ..Outcome::default()
            }));
            let quit = press(&mut app, KeyCode::Char('q'));
            assert_eq!(quit.is_none(), owns_node);
            press(&mut app, KeyCode::Esc);
            let done = vec![transfer(1, TransferState::Done)];
            let mut app = App { pending: 0, ..app };
            app.update(snapshot(vec![], done), Instant::now());
            assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
        }
    }

    #[test]
    fn speed_is_what_was_transferred_lately() {
        let start = Instant::now();
        let at = |done, state| {
            let transfer = Transfer {
                done,
                ..transfer(1, state)
            };
            snapshot(vec![], vec![transfer])
        };
        let second = Duration::from_secs(1);
        let mut app = App::new(at(100, TransferState::Active), false, start);
        assert_eq!(app.speed(1), None);
        app.update(at(500, TransferState::Active), start + 2 * second);
        assert_eq!(app.speed(1), Some(200));
        // Too early to tell
        app.update(at(501, TransferState::Active), start + 2 * second);
        assert_eq!(app.speed(1), Some(200));
        app.update(at(600, TransferState::Active), start + 3 * second);
        assert_eq!(app.speed(1), Some(100));
        // Nothing happens any more
        app.update_speeds(start + 4 * second);
        assert_eq!(app.speed(1), Some(0));
        app.update(at(600, TransferState::Interrupted), start + 5 * second);
        assert_eq!(app.speed(1), None);
    }

    #[test]
    fn paths_are_what_the_user_means() {
        assert_eq!(file_path(" 'My File.txt' "), Path::new("My File.txt"));
        assert_eq!(file_path("\"a b\""), Path::new("a b"));
        let home = std::env::home_dir().unwrap();
        assert_eq!(file_path("~/no such file"), home.join("no such file"));
        assert_eq!(file_path("~//x"), home.join("x"));
        assert_eq!(file_path("~other/x"), Path::new("~other/x"));
        assert_eq!(file_path("'~/x'"), Path::new("~/x"));
        assert_eq!(file_path("My File.txt "), Path::new("My File.txt"));
        for name in ["it's", "rock'n'roll", "'til"] {
            assert_eq!(file_path(name), Path::new(name));
        }
    }

    #[cfg(unix)]
    #[test]
    fn dropped_files_are_the_right_ones() {
        assert_eq!(file_path(r"/x/a\ \(1\)\\b"), Path::new(r"/x/a (1)\b"));
        assert_eq!(file_path(r"'/x/it'\''s' "), Path::new("/x/it's"));
        assert_eq!(file_path(r#""/x/\"a\" \b""#), Path::new(r#"/x/"a" \b"#));

        // Names that only differ in what is easy to lose
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().to_str().unwrap();
        for name in ["report", "report ", r"re\port"] {
            std::fs::write(format!("{dir}/{name}"), "").unwrap();
        }
        for (name, dropped) in [
            ("report", "report "),
            ("report ", r"report\  "),
            (r"re\port", r"re\\port "),
        ] {
            let path = file_path(&format!("{dir}/{dropped}"));
            assert_eq!(path, PathBuf::from(format!("{dir}/{name}")));
        }
        // Even if only the other one is left
        std::fs::remove_file(format!("{dir}/report")).unwrap();
        let path = file_path(&format!("{dir}/report "));
        assert_eq!(path, PathBuf::from(format!("{dir}/report")));
    }
}
