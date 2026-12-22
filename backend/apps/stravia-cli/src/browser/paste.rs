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

pub(super) async fn read(redirect_uri: &str, state: &str) -> Option<Result<String>> {
    let Ok(mut terminal) = Terminal::hide() else {
        eprintln!("warning: Cannot hide terminal input. Waiting for the browser callback.");
        return None;
    };
    eprintln!(
        "If the browser cannot reach this machine, paste the full callback URL from its address bar and press Enter:\n{redirect_uri}?…"
    );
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
                    eprintln!(
                        "Invalid callback URL. Paste the full URL for this login and press Enter:"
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
