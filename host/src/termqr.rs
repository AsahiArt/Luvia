use std::io::{self, Write};
use std::process::{Command, Stdio};

use crate::error::{Error, Result};

fn spawn_error(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::NotFound {
        Error::new("missing_qrencode", "Terminal QR codes require qrencode. Install it with `brew install qrencode` (Homebrew) or `apt install qrencode` (Debian/Ubuntu), or use --no-qr.")
    } else {
        Error::new("qrencode", format!("cannot run qrencode: {error}"))
    }
}

/// Check before creating a grant or starting the invitation listener.
pub fn require_qrencode() -> Result<()> {
    let status = Command::new("qrencode")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(spawn_error)?;
    if !status.success() {
        return Err(Error::new(
            "qrencode",
            format!("qrencode --version exited with {status}"),
        ));
    }
    Ok(())
}

pub fn render_qr(code: &str) -> Result<String> {
    let mut child = Command::new("qrencode")
        .args(["-t", "ANSIUTF8", "-l", "L", "-m", "4", "-o", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(spawn_error)?;
    // The invitation secret goes only to stdin, without an encoded newline.
    let written = child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(code.as_bytes());
    let output = child.wait_with_output()?;
    if !output.status.success() || output.stdout.is_empty() {
        return Err(Error::new(
            "qrencode",
            format!("qrencode produced no usable QR ({}).", output.status),
        ));
    }
    written?;
    String::from_utf8(output.stdout)
        .map_err(|_| Error::new("qrencode", "invalid UTF-8 from qrencode"))
}
