//! 终端输入仅用于一次登录。回跳、超时和 Ctrl-C 都不能等用户再按一次回车。
use super::{Result, parse_callback};
use std::io::{self, BufRead, Read};
use tokio::sync::oneshot;

#[cfg(unix)]
use rustix::termios::{self, LocalModes, OptionalActions, Termios};

#[cfg(unix)]
struct RestoreEcho(Termios);

#[cfg(unix)]
impl RestoreEcho {
    fn hide() -> io::Result<Self> {
        let original = termios::tcgetattr(io::stdin())?;
        let mut hidden = original.clone();
        hidden.local_modes.remove(LocalModes::ECHO);
        termios::tcsetattr(io::stdin(), OptionalActions::Now, &hidden)?;
        Ok(Self(original))
    }
}

#[cfg(unix)]
impl Drop for RestoreEcho {
    fn drop(&mut self) {
        if termios::tcsetattr(io::stdin(), OptionalActions::Now, &self.0).is_err() {
            eprintln!("warning: Cannot restore terminal echo. Run `stty echo`.");
        }
    }
}

async fn line() -> io::Result<String> {
    let (send, receive) = oneshot::channel();
    // Tokio 关闭时会等待阻塞任务。独立线程只读一行，未完成时随 CLI 进程退出。
    std::thread::Builder::new().spawn(move || {
        let mut input = String::new();
        let read = io::stdin().lock().take(8192).read_line(&mut input);
        let _ = send.send(read.map(|_| input));
    })?;
    receive.await.map_err(io::Error::other)?
}

pub(super) async fn read(redirect_uri: &str, state: &str) -> Option<Result<String>> {
    #[cfg(unix)]
    let Ok(_echo) = RestoreEcho::hide() else {
        eprintln!("warning: Cannot hide terminal input. Waiting for the browser callback.");
        return None;
    };
    eprintln!(
        "If the browser cannot reach this machine, paste the full callback URL from its address bar and press Enter:\n{redirect_uri}?…"
    );
    loop {
        let Ok(input) = line().await else {
            eprintln!("warning: Cannot read terminal input. Waiting for the browser callback.");
            return None;
        };
        if input.is_empty() {
            return None;
        }
        if input.ends_with('\n')
            && let Some(outcome) = parse_callback(input.trim(), redirect_uri, state)
        {
            return Some(outcome);
        }
        eprintln!("Invalid callback URL. Paste the full URL for this login and press Enter:");
    }
}
