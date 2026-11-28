use std::io::{self, BufRead, Write};

use crate::input::TetrisAction;

pub fn parse_action(action: &str) -> Option<TetrisAction> {
    match action {
        "C" => Some(TetrisAction::C),
        "W" => Some(TetrisAction::W),
        "L" => Some(TetrisAction::L),
        "R" => Some(TetrisAction::R),
        "D" => Some(TetrisAction::D),
        "H" => Some(TetrisAction::H),
        "E" => Some(TetrisAction::E),
        _ => None,
    }
}

pub fn action_to_char(action: TetrisAction) -> char {
    match action {
        TetrisAction::C => 'C',
        TetrisAction::W => 'W',
        TetrisAction::L => 'L',
        TetrisAction::R => 'R',
        TetrisAction::D => 'D',
        TetrisAction::H => 'H',
        TetrisAction::E => 'E',
    }
}

pub fn valid_username(username: &str) -> bool {
    !username.is_empty()
        && username.len() <= 32
        && username.bytes().all(|b| b.is_ascii_graphic())
}

pub fn send_line(
    writer: &mut impl Write,
    message: &str,
) -> io::Result<()> {
    writeln!(writer, "{message}")?;
    writer.flush()
}

pub fn read_line(
    reader: &mut impl BufRead,
) -> io::Result<String> {
    let mut line = String::new();

    if reader.read_line(&mut line)? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Connection closed",
        ));
    }

    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

pub fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn seed_bytes(seed: u128) -> [u8; 16] {
    seed.to_le_bytes()
}