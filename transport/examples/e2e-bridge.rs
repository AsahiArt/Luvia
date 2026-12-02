//! Stdio adapter for scripts/verify-e2e.py. Each invocation uses the phone's
//! pinned SSH transport and device proof before forwarding any UHP frames.

use std::error::Error;

use luvia_transport::SshConnection;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn main() -> Result<(), Box<dyn Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(forward());
    // A pending stdin read can outlive the remote channel when the host exits.
    runtime.shutdown_background();
    result
}

async fn forward() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [key_path, user, port, host_id, device_id, pins @ ..] = args.as_slice() else {
        return Err("expected key path, user, port, host ID, device ID and host key pins".into());
    };
    let connection = SshConnection::connect(
        "127.0.0.1".into(),
        port.parse()?,
        user.clone(),
        pins.to_vec(),
        std::fs::read_to_string(key_path)?,
        host_id.clone(),
        device_id.clone(),
    )
    .await?;
    let channel = connection.open_authenticated_bridge().await?;
    let upstream = async {
        let mut stdin = tokio::io::stdin();
        let mut buffer = [0; 8192];
        loop {
            let count = stdin.read(&mut buffer).await?;
            if count == 0 {
                return Ok::<_, Box<dyn Error>>(());
            }
            channel.write(buffer[..count].to_vec()).await?;
        }
    };
    let downstream = async {
        let mut stdout = tokio::io::stdout();
        loop {
            let chunk = channel.read(64 * 1024).await?;
            stdout.write_all(&chunk.data).await?;
            stdout.flush().await?;
            if chunk.eof {
                return Ok::<_, Box<dyn Error>>(());
            }
        }
    };
    tokio::select! {
        result = upstream => result?,
        result = downstream => result?,
    }
    channel.shutdown().await?;
    connection.shutdown().await?;
    Ok(())
}
