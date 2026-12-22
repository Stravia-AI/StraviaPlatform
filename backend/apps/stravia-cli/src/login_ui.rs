//! 登录提示只写 stderr。管道中的 URL 和 Code: 保持独占一行，方便脚本读取。
use std::{
    env,
    io::{self, IsTerminal, Write},
    time::Duration,
};
use url::Url;

fn styled() -> bool {
    io::stderr().is_terminal()
        && env::var_os("NO_COLOR").is_none()
        && env::var_os("TERM").is_none_or(|term| term != "dumb")
}

fn accent(ansi: &'static str, plain: &'static str) -> &'static str {
    if styled() { ansi } else { plain }
}

pub(super) fn instructions(url: &Url, code: Option<&str>) {
    let (title, first) = if code.is_some() {
        ("Device login", "Open this link on another device:")
    } else {
        ("Browser login", "Open this link in your browser:")
    };
    let color = styled();
    if color {
        eprintln!(
            "\n\x1b[1mStravia CLI · {title}\x1b[0m\n\n\x1b[1;36m1.\x1b[0m {first}\n   \x1b[4;36m{url}\x1b[0m"
        );
    } else {
        eprintln!("\nStravia CLI · {title}\n\n1. {first}\n{url}");
    }
    let step = if color { "\x1b[1;36m2.\x1b[0m" } else { "2." };
    if let Some(code) = code {
        eprintln!("\n{step} Enter this one-time code and approve Stravia CLI:");
        if color {
            eprintln!("   \x1b[1;7m {code} \x1b[0m\n");
        } else {
            eprintln!("Code: {code}");
        }
    } else {
        eprintln!("\n{step} Review and approve Stravia CLI.\n");
    }
}

pub(super) fn warning(message: &str) {
    let mark = accent("\x1b[1;33m!\x1b[0m", "!");
    eprintln!("{mark} {message}");
}

pub(super) fn paste(redirect: &str) {
    let mark = accent("\x1b[1;36m?\x1b[0m", "?");
    let hidden = accent("\x1b[1mInput is hidden.\x1b[0m", "Input is hidden.");
    eprintln!(
        "{mark} If the browser can't connect, paste the full callback URL\n  from the address bar and press Enter. {hidden}\n  Starts with: {redirect}?…\n  Ctrl-C to cancel."
    );
}

pub(super) fn error(message: &str) {
    let mark = accent("\x1b[1;31m✗\x1b[0m", "✗");
    eprintln!("\n{mark} {message}");
}

pub(super) fn success(instance: &str, json: bool) {
    let label = accent("\x1b[1;32m✓ Signed in\x1b[0m", "✓ Signed in");
    if json {
        eprintln!("\n{label} to {}.", instance.escape_debug());
    } else {
        eprintln!("\n{label}");
    }
}

const WAIT: &str = "Waiting for approval (Ctrl-C to cancel)";

// 由等待批准的 future 持有，不派生后台任务。收到信号或回跳时同步清理。
struct Spinner;

impl Drop for Spinner {
    fn drop(&mut self) {
        // 终端可能已经挂断；清理不能在析构期间 panic。
        io::stderr().write_all(b"\r\x1b[2K\x1b[?25h").ok();
    }
}

pub(super) async fn waiting<T>(approval: impl Future<Output = T>) -> T {
    if !styled() {
        eprintln!("{WAIT}...");
        return approval.await;
    }
    let _spinner = Spinner;
    eprint!("\x1b[?25l\x1b[36m⠋\x1b[0m {WAIT}");
    let animate = async {
        for frame in "⠙⠹⠸⠼⠴⠦⠧⠇⠏⠋".chars().cycle() {
            tokio::time::sleep(Duration::from_millis(100)).await;
            eprint!("\r\x1b[36m{frame}\x1b[0m");
        }
    };
    tokio::select! {
        result = approval => result,
        () = animate => unreachable!("spinner cycles until approval or cancellation"),
    }
}
