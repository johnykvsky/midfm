//! Text for other programs. Not to be confused with files to copy or move.

use std::io::{self, Write};
use std::process::{Command, Stdio};

use crate::config::in_path;

/// Uses the clipboard tool of the system, or else asks the terminal. The latter
/// also works over ssh, but not every terminal allows it.
pub fn copy(text: &[u8]) -> io::Result<()> {
    match tool() {
        Some((name, arguments)) => {
            let mut child = Command::new(name)
                .args(arguments)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            // Closed at the end of the statement: the tool waits for that.
            let written = child.stdin.take().map(|mut pipe| pipe.write_all(text));
            let status = child.wait()?;
            written.transpose()?;
            if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!("{name} failed ({status})")))
            }
        }
        None => {
            let mut out = io::stdout().lock();
            write!(out, "\x1b]52;c;{}\x07", base64(text))?;
            out.flush()
        }
    }
}

fn tool() -> Option<(&'static str, &'static [&'static str])> {
    let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    // The clipboard of the other computer would be of no use.
    if set("SSH_CONNECTION") {
        return None;
    }
    if cfg!(target_os = "macos") {
        return Some(("pbcopy", &[]));
    }
    if set("WAYLAND_DISPLAY") && in_path("wl-copy") {
        return Some(("wl-copy", &[]));
    }
    if set("DISPLAY") {
        if in_path("xclip") {
            return Some(("xclip", &["-selection", "clipboard"]));
        }
        if in_path("xsel") {
            return Some(("xsel", &["--clipboard", "--input"]));
        }
    }
    None
}

fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in data.chunks(3) {
        let byte = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..4 {
            let digit = DIGITS[(bits >> (18 - 6 * i)) as usize & 63];
            text.push(if i <= chunk.len() {
                char::from(digit)
            } else {
                '='
            });
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_like_everyone_else() {
        for (data, text) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("/ż?>", "L8W8Pz4="),
        ] {
            assert_eq!(base64(data.as_bytes()), text);
        }
    }
}
