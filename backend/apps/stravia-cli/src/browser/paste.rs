//! 输入只由当前登录 future 持有；任一分支退出即丢弃未提交的行并恢复终端。
use super::{Result, parse_callback};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix::Terminal;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::Terminal;

pub(crate) async fn key() -> Result<String> {
    use std::io::{self, IsTerminal, Read};
    let failed = |_| crate::Error::Failed("Cannot read API key securely.");
    let mut bytes = Vec::new();
    if io::stdin().is_terminal() {
        let mut terminal = Terminal::hide().map_err(failed)?;
        eprintln!("Paste API key (hidden; existing keys cannot be retrieved):");
        let mut chunk = [0; 256];
        'input: while bytes.len() <= 8192 {
            let n = terminal.read(&mut chunk).await.map_err(failed)?;
            for &b in &chunk[..n] {
                match b {
                    b'\r' | b'\n' => break 'input,
                    4 => return Err(crate::Error::Usage("Cancelled.")),
                    8 | 127 => {
                        bytes.pop();
                    }
                    21 => bytes.clear(),
                    _ => bytes.push(b),
                }
            }
        }
    } else {
        io::stdin()
            .lock()
            .take(8193)
            .read_to_end(&mut bytes)
            .map_err(failed)?;
    }
    let invalid = crate::Error::Usage("Expected one API key on stdin.");
    let key = str::from_utf8(&bytes).map_err(|_| invalid.clone())?.trim();
    if bytes.len() > 8192 || key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid);
    }
    Ok(key.to_owned())
}

pub(super) async fn read(
    redirect_uri: &str,
    state: &str,
    ui: crate::login_ui::LoginUi,
) -> Option<Result<String>> {
    let Ok(mut terminal) = Terminal::hide() else {
        eprintln!("warning: Cannot hide terminal input. Waiting for the browser callback.");
        return None;
    };
    ui.paste(redirect_uri);
    let mut input = Vec::new();
    let mut chunk = [0; 256];
    let mut overflow = false;
    loop {
        let Ok(n) = terminal.read(&mut chunk).await else {
            eprintln!("warning: Cannot read terminal input. Waiting for the browser callback.");
            return None;
        };
        for &byte in &chunk[..n] {
            match byte {
                b'\r' | b'\n' => {
                    if !overflow
                        && let Ok(line) = str::from_utf8(&input)
                        && let Some(outcome) = parse_callback(line.trim(), redirect_uri, state)
                    {
                        return Some(outcome);
                    }
                    ui.error(
                        "Invalid callback URL. Paste the full URL again and press Enter (input hidden).",
                    );
                    input.clear();
                    overflow = false;
                }
                4 => return None, // Ctrl-D
                8 | 127 => {
                    input.pop();
                }
                21 => input.clear(), // Ctrl-U
                _ if input.len() < 8192 => input.push(byte),
                _ => overflow = true,
            }
        }
    }
}
