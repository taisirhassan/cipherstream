//! Which names a file can have, and what is done about text from other peers.

/// Leaves room for the number that is added to a name that is taken
const MAX_NAME_SIZE: usize = 240;

/// Check that a name from another peer stays inside the download directory, and
/// is what it looks like
pub fn check_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        Err("not a file name")
    } else if name.len() > MAX_NAME_SIZE {
        Err("the file name is too long")
    } else if name.contains(is_deceptive) {
        Err("the file name contains invisible characters")
    } else if cfg!(windows) && !is_windows_name(name) {
        Err("the file name is not possible on Windows")
    } else {
        Ok(())
    }
}

/// Characters that can change how text is displayed: control characters, which a
/// terminal may obey, and those that change the direction of the text
fn is_deceptive(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn is_windows_name(name: &str) -> bool {
    // These refer to devices, whatever the extension
    let device = name.split('.').next().unwrap_or_default().trim_end();
    let device = device.to_ascii_uppercase();
    let numbered = |prefix| {
        device.strip_prefix(prefix).is_some_and(|n: &str| {
            let mut n = n.chars();
            // Those with superscript digits exist as well
            matches!(n.next(), Some('1'..='9' | '¹' | '²' | '³')) && n.next().is_none()
        })
    };
    !(name.contains(['<', '>', ':', '"', '|', '?', '*'])
        || name.ends_with(['.', ' '])
        || matches!(&device[..], "CON" | "PRN" | "AUX" | "NUL")
        || numbered("COM")
        || numbered("LPT"))
}

/// Make text from another peer safe to show
pub fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| !is_deceptive(*c))
        .take(200)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_leave_the_directory_or_deceive() {
        for name in ["a.txt", ".hidden", "ünï cödé 日本.txt", "a..b"] {
            assert_eq!(check_name(name), Ok(()), "{name}");
        }
        let long = "x".repeat(MAX_NAME_SIZE + 1);
        for name in ["", ".", "..", "/etc/passwd", "../a", "a\\b", &long] {
            assert!(check_name(name).is_err(), "{name}");
        }
        for name in ["a\0", "a\nb", "\x1b[2Jcleared", "gpj.\u{202e}exe"] {
            assert!(check_name(name).is_err(), "{name:?}");
            assert_eq!(check_name(&printable(name)), Ok(()));
        }

        for name in ["CON", "nul.txt", "com1.log", "a:b", "a.", "a?"] {
            assert!(!is_windows_name(name), "{name}");
        }
        for name in ["console", "a.txt", "COM", "com10", "com0", "COMA.txt"] {
            assert!(is_windows_name(name), "{name}");
        }
    }
}
