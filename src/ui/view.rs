//! Draws the interactive mode.

use super::app::{App, Focus, Question};
use crate::console::{describe, format_size, peer_state, percent, relation};
use cipherstream::{
    file_transfer::{Direction, Transfer, TransferState},
    infrastructure::network::PeerStatus,
};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Paragraph, Row, Table, TableState},
};

const PROGRESS_WIDTH: usize = 10;

/// With less than this many rows, there is only space for one of the tables
const BOTH_TABLES_HEIGHT: u16 = 20;

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let borders = 2;
    let details = wrap(details(app), area.width.saturating_sub(borders).into());
    let details_rows = u16::try_from(details.len()).unwrap_or(u16::MAX);
    let details_rows = details_rows.saturating_add(borders);
    let details_height = Constraint::Length(details_height(details_rows, area));
    // Peers need less space, as most people know only a few
    let (peers, transfers, details_height) = match app.focus {
        _ if app.only_details => (0, 0, Constraint::Fill(1)),
        _ if area.height >= BOTH_TABLES_HEIGHT => (2, 3, details_height),
        Focus::Peers => (1, 0, details_height),
        Focus::Transfers => (0, 1, details_height),
    };
    let footer = if app.prompt.is_some() { 3 } else { 2 };
    let rows = Layout::vertical([
        Constraint::Length(2),
        Constraint::Fill(peers),
        Constraint::Fill(transfers),
        details_height,
        Constraint::Length(footer),
    ]);
    let [header, peers, transfers, details_area, footer] = rows.areas(area);
    draw_header(frame, app, header);
    draw_peers(frame, app, peers);
    draw_transfers(frame, app, transfers);
    let title = match app.only_details {
        // Do not let anybody think that a cut off name is all of it
        true if details_rows > details_area.height => " Details (cut off, enlarge the window) ",
        true => " Details (Enter: back) ",
        false => " Details (Enter: enlarge) ",
    };
    let block = Block::bordered().title(title).dim();
    let details = Paragraph::new(details).style(Color::Reset).block(block);
    frame.render_widget(details, details_area);
    draw_footer(frame, app, footer);
}

/// The addresses of a peer without its ID, which is shown next to them
fn short_addresses(addresses: &[String], peer: &str) -> String {
    let end = format!("/p2p/{peer}");
    let short = addresses
        .iter()
        .map(|address| address.strip_suffix(&end).unwrap_or(address));
    short.collect::<Vec<_>>().join("  ")
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let addresses = short_addresses(app.addresses(), app.peer_id());
    // In here because the transfers are not always visible
    let questions = match (app.questions(), app.focus) {
        (0, _) => String::new(),
        (count, Focus::Peers) => format!(" {count} waiting for your answer (Tab) "),
        (count, Focus::Transfers) => format!(" {count} waiting for your answer "),
    };
    let lines = vec![
        Line::from(vec![
            " CipherStream ".bold().reversed(),
            questions.yellow().bold(),
            " ".into(),
            app.peer_id().into(),
        ]),
        Line::from(format!(" {addresses}")).dim(),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_peers(frame: &mut Frame, app: &App, area: Rect) {
    let peers = app.peers();
    let mut title = format!(" Peers ({}) ", peers.len());
    if app.hidden_peers() > 0 {
        title = format!("{title}- {} others hidden (p) ", app.hidden_peers());
    }
    let selected = app.selected_peer().map(|peer| &peer.id);
    let index = peers.iter().position(|peer| Some(&peer.id) == selected);
    let rows = peers.iter().map(|peer| {
        let color = if peer.connected {
            Color::Green
        } else {
            Color::Reset
        };
        Row::new([
            Span::raw(peer.id.as_str()),
            Span::styled(peer_state(peer), color),
            Span::raw(short_addresses(&peer.addresses, &peer.id)),
        ])
    });
    let widths = [
        Constraint::Length(52),
        Constraint::Length(13),
        Constraint::Fill(1),
    ];
    let table = Table::new(rows, widths).header(Row::new(["PEER ID", "STATUS", "ADDRESS"]).dim());
    let hint = "No peers found yet. Press o to connect to one by its address.";
    let hint = peers.is_empty().then_some(hint);
    let is_focused = app.focus == Focus::Peers;
    draw_table(frame, area, table, title, index, is_focused, hint);
}

fn draw_transfers(frame: &mut Frame, app: &App, area: Rect) {
    let transfers = app.transfers();
    let title = format!(" Transfers ({}) ", transfers.len());
    let selected = app.selected_transfer().map(|transfer| transfer.id);
    let index = transfers.iter().position(|t| Some(t.id) == selected);
    // The first one has the largest ID
    let id_width = transfers.first().map_or(0, |t| t.id.to_string().len());
    let id_width = id_width.max(4);
    let rows = transfers.iter().map(|transfer| {
        let direction = match transfer.direction {
            Direction::Sending => "out",
            Direction::Receiving => "in",
        };
        Row::new([
            Span::raw(format!("{:>id_width$}", transfer.id)),
            Span::raw(direction),
            Span::raw(transfer.name.as_str()),
            Span::raw(format!("{:>9}", format_size(transfer.size))),
            Span::raw(progress_bar(transfer)),
            state(app, transfer),
        ])
    });
    let widths = [
        Constraint::Length(id_width as u16),
        Constraint::Length(3),
        Constraint::Fill(1),
        Constraint::Length(9),
        Constraint::Length(PROGRESS_WIDTH as u16 + 5),
        Constraint::Fill(1),
    ];
    let header = [
        format!("{:>id_width$}", "ID"),
        String::new(),
        "FILE".into(),
        "     SIZE".into(),
        "PROGRESS".into(),
        "STATUS".into(),
    ];
    let table = Table::new(rows, widths).header(Row::new(header).dim());
    let hint = "No transfers yet. Select a peer and press s to send it a file.";
    let hint = transfers.is_empty().then_some(hint);
    let is_focused = app.focus == Focus::Transfers;
    draw_table(frame, area, table, title, index, is_focused, hint);
}

/// Draw a table, or the hint in its place
fn draw_table(
    frame: &mut Frame,
    area: Rect,
    table: Table,
    title: String,
    selected: Option<usize>,
    is_focused: bool,
    hint: Option<&str>,
) {
    let block = Block::bordered().title(title);
    let block = if is_focused {
        block.cyan()
    } else {
        block.dim()
    };
    if let Some(hint) = hint {
        frame.render_widget(Paragraph::new(hint).dim().block(block), area);
        return;
    }
    // Do not rely on colors to tell which one is selected, and in which table
    let (style, symbol) = if is_focused {
        (Style::new().reversed(), "> ")
    } else {
        (Style::new(), "  ")
    };
    let table = table
        .block(block)
        .style(Color::Reset)
        .row_highlight_style(style)
        .highlight_symbol(symbol);
    let mut state = TableState::new().with_selected(selected);
    frame.render_stateful_widget(table, area, &mut state);
}

/// `████░░░░░░  45%`
fn progress_bar(transfer: &Transfer) -> String {
    let percent = percent(transfer).min(100);
    let done = percent as usize * PROGRESS_WIDTH / 100;
    let (done, rest) = ("█".repeat(done), "░".repeat(PROGRESS_WIDTH - done));
    format!("{done}{rest} {percent:>3}%")
}

/// What a transfer is doing, and how fast
fn state(app: &App, transfer: &Transfer) -> Span<'static> {
    match (&transfer.state, app.speed(transfer.id)) {
        (TransferState::Asking, _) => "a: accept, r: refuse".yellow().bold(),
        (TransferState::Done, _) => describe(transfer).green(),
        (TransferState::Refused(_) | TransferState::Failed(_), _) => describe(transfer).red(),
        (_, Some(speed)) => format!("{}, {}/s", describe(transfer), format_size(speed)).into(),
        (_, None) => describe(transfer).into(),
    }
}

/// Everything about what is selected, as the tables cut it off
fn details(app: &App) -> Vec<Line<'_>> {
    let details = match app.focus {
        Focus::Peers => app.selected_peer().map(peer_details),
        Focus::Transfers => {
            let transfer = app.selected_transfer();
            transfer.map(|transfer| transfer_details(app, transfer))
        }
    };
    details.unwrap_or_default()
}

/// Wrap lines wherever they reach the width. Doing so between words, as
/// [`Paragraph`] does it, could take more rows than there are for a long name.
fn wrap(lines: Vec<Line>, width: usize) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    for line in lines {
        let mut row = Line::default();
        for part in line.styled_graphemes(Style::new()) {
            let part = Span::styled(part.symbol.to_string(), part.style);
            if row.width() + part.width() > width {
                rows.push(std::mem::take(&mut row));
            }
            row.push_span(part);
        }
        rows.push(row);
    }
    rows
}

/// How many rows the details get along with their borders: as many as they need,
/// unless that is too much of the screen
fn details_height(needed: u16, area: Rect) -> u16 {
    // The header, a table with one row and the footer
    let others = 2 + 4 + 3;
    let available = area.height.saturating_sub(others);
    needed.clamp(6, (area.height / 3).max(6)).min(available)
}

fn peer_details(peer: &PeerStatus) -> Vec<Line<'_>> {
    let software = match (peer.cipherstream, peer.connected) {
        (true, _) => "runs CipherStream",
        (false, true) => "does not run CipherStream",
        (false, false) => "not known if it runs CipherStream",
    };
    vec![
        Line::from(peer.id.as_str()),
        Line::from(format!("{}, {software}", peer_state(peer))),
        Line::from(short_addresses(&peer.addresses, &peer.id)),
    ]
}

fn transfer_details<'a>(app: &App, transfer: &'a Transfer) -> Vec<Line<'a>> {
    let Transfer { id, name, peer, .. } = transfer;
    let size = format_size(transfer.size);
    // The name can be long, so it comes after what matters more
    let mut lines = vec![
        Line::from(format!("{id} {} {peer}", relation(transfer))),
        Line::from(state(app, transfer)),
        Line::from(format!("{size}, {name}")),
    ];
    if let Some(path) = &transfer.path {
        lines.push(Line::from(path.display().to_string()));
    }
    lines
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let Some(prompt) = &app.prompt else {
        let message = app.message.as_ref().map(|message| {
            let line = Line::from(format!(" {}", message.text));
            if message.is_error {
                line.red()
            } else {
                line.green()
            }
        });
        let quit = if app.owns_node {
            "q stop the node"
        } else {
            "q close (node keeps running)"
        };
        let keys = match app.focus {
            Focus::Peers => "s send file  o connect  p all peers",
            Focus::Transfers => "a accept  r refuse  c cancel",
        };
        // Fits into 80 columns
        let keys = format!(" Tab ↑↓ move  {keys}  {quit}");
        let lines = vec![message.unwrap_or_default(), Line::from(keys).dim()];
        frame.render_widget(Paragraph::new(lines), area);
        return;
    };

    let question = match &prompt.question {
        Question::Connect => "Connect to which peer ID or address?".into(),
        Question::Send { peer } => format!("Which file to send to {peer}?"),
        Question::Cancel { name, .. } => format!("Cancel {name}?"),
        Question::Quit if app.owns_node => "Stop the node and interrupt what it is doing?".into(),
        Question::Quit => "Not everything you asked for is done yet. Close anyway?".into(),
    };
    let [question_area, input_area, keys_area] =
        Layout::vertical([Constraint::Length(1); 3]).areas(area);
    frame.render_widget(Line::from(format!(" {question}")).yellow(), question_area);
    let keys = if prompt.question.wants_text() {
        let input = Line::from(format!(" > {}", prompt.input));
        // Keep the end in view, with the cursor after it
        let width = input.width() as u16;
        let hidden = (width + 1).saturating_sub(input_area.width.max(1));
        frame.render_widget(Paragraph::new(input).scroll((0, hidden)), input_area);
        frame.set_cursor_position(Position::new(input_area.x + width - hidden, input_area.y));
        " Enter confirm  Esc back"
    } else {
        " y yes  n no"
    };
    frame.render_widget(Line::from(keys).dim(), keys_area);
}

#[cfg(test)]
mod tests {
    use super::super::app::tests::{app, peer, press, transfer};
    use super::*;
    use ratatui::{Terminal, backend::TestBackend, crossterm::event::KeyCode};

    fn draw_on(app: &App, width: u16, height: u16) -> TestBackend {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        terminal.backend().clone()
    }

    fn screen(app: &App, width: u16, height: u16) -> String {
        draw_on(app, width, height).to_string()
    }

    #[test]
    fn it_shows_everything() {
        let transfers = vec![
            Transfer {
                done: 450,
                ..transfer(1, TransferState::Active)
            },
            transfer(2, TransferState::Asking),
        ];
        let mut app = app(vec![peer("peer-1", true), peer("dht", false)], transfers);
        let text = screen(&app, 120, 30);
        for expected in [
            "our-id",
            "/ip4/192.0.2.7/tcp/8000",
            "Peers (1) - 1 others hidden (p)",
            "> peer-1",
            "connected, runs CipherStream",
            " 1 waiting for your answer (Tab) ",
            "Transfers (2)",
            "████░░░░░░  45%",
            "a: accept, r: refuse",
            "s send file",
        ] {
            assert!(text.contains(expected), "{expected}:\n{text}");
        }

        let hints = "all peers  q close (node keeps running)";
        assert!(screen(&app, 80, 24).contains(hints));
        press(&mut app, KeyCode::Tab);
        assert!(screen(&app, 80, 24).contains("cancel  q close (node keeps running)"));
        let text = screen(&app, 120, 30);
        for expected in [">    2 in  file-2.txt", "2 from peer-1", "a accept"] {
            assert!(text.contains(expected), "{expected}:\n{text}");
        }
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('s'));
        let text = screen(&app, 120, 30);
        assert!(text.contains("Which file to send to peer-1?"), "{text}");
    }

    #[test]
    fn it_shows_how_many_peers_a_file_comes_from() {
        for (sources, state, expected) in [
            (3, TransferState::Active, "receiving from 3 peers"),
            (1, TransferState::Active, "receiving from 1 peer"),
            (0, TransferState::Interrupted, "interrupted, looking for"),
        ] {
            let transfers = vec![Transfer {
                sources: Some(sources),
                ..transfer(1, state)
            }];
            let mut app = app(vec![], transfers);
            press(&mut app, KeyCode::Tab);
            let text = screen(&app, 80, 24);
            assert!(text.contains(expected), "{expected}:\n{text}");
            assert!(text.contains("1 published by peer-1"), "{text}");
        }
    }

    #[test]
    fn what_matters_is_visible_on_a_small_screen() {
        let id = 1_234_567;
        let transfers = vec![Transfer {
            name: format!("{}.txt", "long name ".repeat(24)),
            peer: "p".repeat(52),
            ..transfer(id, TransferState::Asking)
        }];
        let mut app = app(vec![peer("peer-1", true)], transfers);
        let text = screen(&app, 60, 15);
        assert!(text.contains("> peer-1"), "{text}");
        assert!(text.contains("1 waiting for your answer (Tab)"), "{text}");
        press(&mut app, KeyCode::Tab);
        let text = screen(&app, 60, 15);
        for expected in ["> 1234567 in", "1234567 from", "a: accept, r: refuse"] {
            assert!(text.contains(expected), "{expected}:\n{text}");
        }
        press(&mut app, KeyCode::Char('c'));
        let text = screen(&app, 60, 15);
        for expected in ["> 1234567 in", "Cancel long name", "y yes  n no"] {
            assert!(text.contains(expected), "{expected}:\n{text}");
        }
        let text = screen(&app, 40, 12);
        assert!(text.contains("> 1234567 in"), "{text}");
        assert!(text.contains("y yes  n no"), "{text}");
        press(&mut app, KeyCode::Esc);

        // All of the name, which cannot be longer than this
        press(&mut app, KeyCode::Enter);
        let text = screen(&app, 60, 14);
        assert!(text.contains("name .txt"), "{text}");
        assert!(text.contains("1 waiting for your answer"), "{text}");
        assert!(text.contains("Details (Enter: back)"), "{text}");
        assert!(screen(&app, 60, 13).contains("Details (cut off"));
        press(&mut app, KeyCode::Enter);
        assert!(screen(&app, 60, 14).contains("Transfers (1)"));
    }

    #[test]
    fn the_end_of_a_long_input_is_visible() {
        let mut app = app(vec![], vec![]);
        press(&mut app, KeyCode::Char('o'));
        for c in ('a'..='z').chain('0'..='9') {
            press(&mut app, KeyCode::Char(c));
        }
        let text = screen(&app, 20, 20);
        assert!(text.contains("\"rstuvwxyz0123456789 \""), "{text}");
    }

    #[test]
    fn every_size_works() {
        let mut app = app(
            vec![peer("peer-1", true)],
            vec![transfer(1, TransferState::Asking)],
        );
        for _ in 0..2 {
            for width in [0, 1, 2, 3, 5, 10, 30, 70] {
                for height in [0, 1, 2, 3, 5, 8, 12, 16] {
                    draw_on(&app, width, height);
                }
            }
            press(&mut app, KeyCode::Char('s'));
        }
    }
}
