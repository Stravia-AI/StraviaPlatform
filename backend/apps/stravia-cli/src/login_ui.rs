//! 登录提示只写 stderr。管道中的 URL 和 Code: 保持独占一行，方便脚本读取。
use std::{
    env,
    io::{self, IsTerminal, Write},
    time::Duration,
};
use url::Url;

#[cfg(windows)]
mod windows;

#[derive(Clone, Copy)]
pub(crate) struct LoginUi {
    styled: bool,
}

impl LoginUi {
    pub(crate) fn new(explicit_json: bool) -> Self {
        let styled = !explicit_json
            && (io::stderr().is_terminal() || env::var_os("FORCE_COLOR").is_some_and(|s| s != "0"))
            && env::var_os("NO_COLOR").is_none()
            && env::var_os("TERM").is_none_or(|term| term != "dumb");
        #[cfg(windows)]
        let styled = styled && windows::stderr_supports_vt();
        Self { styled }
    }

    fn accent(self, ansi: &'static str, plain: &'static str) -> &'static str {
        if self.styled { ansi } else { plain }
    }

    pub(super) fn instructions(self, url: &Url, code: Option<&str>) {
        let (title, first) = if code.is_some() {
            ("Device login", "Open this link on another device:")
        } else {
            ("Browser login", "Open this link in your browser:")
        };
        if self.styled {
            eprintln!(
                "\n\x1b[1mStravia CLI · {title}\x1b[0m\n\n\x1b[1;36m1.\x1b[0m {first}\n   \x1b[4;36m{url}\x1b[0m"
            );
        } else {
            eprintln!("\nStravia CLI · {title}\n\n1. {first}\n{url}");
        }
        let step = self.accent("\x1b[1;36m2.\x1b[0m", "2.");
        if let Some(code) = code {
            eprintln!("\n{step} Enter this one-time code and approve Stravia CLI:");
            if self.styled {
                eprintln!("   \x1b[1;7m {code} \x1b[0m\n");
            } else {
                eprintln!("Code: {code}");
            }
        } else {
            eprintln!("\n{step} Review and approve Stravia CLI.\n");
        }
    }

    pub(super) fn warning(self, message: &str) {
        let mark = self.accent("\x1b[1;33m!\x1b[0m", "!");
        eprintln!("{mark} {message}");
    }

    pub(super) fn paste(self, redirect: &str) {
        let mark = self.accent("\x1b[1;36m?\x1b[0m", "?");
        let hidden = self.accent("\x1b[1mInput is hidden.\x1b[0m", "Input is hidden.");
        eprintln!(
            "{mark} If the browser can't connect, paste the full callback URL\n  from the address bar and press Enter. {hidden}\n  Starts with: {redirect}?…\n  Ctrl-C to cancel."
        );
    }

    pub(super) fn error(self, message: &str) {
        let mark = self.accent("\x1b[1;31m✗\x1b[0m", "✗");
        // 取消可能源于终端挂断，不能因诊断输出失败覆盖原退出码。
        draw(format_args!("\n{mark} {message}\n")).ok();
    }

    pub(super) fn success(self, instance: &str, json: bool) {
        let label = self.accent("\x1b[1;32m✓ Signed in\x1b[0m", "✓ Signed in");
        if json {
            draw(format_args!("\n{label} to {}.\n", instance.escape_debug())).ok();
        } else {
            draw(format_args!("\n{label}\n")).ok();
        }
    }

    pub(super) async fn waiting<T>(self, approval: impl Future<Output = T>) -> T {
        if !self.styled {
            eprintln!("Waiting for approval (Ctrl-C to cancel)...");
            return approval.await;
        }
        let mut approval = std::pin::pin!(approval);
        tokio::select! {
            result = &mut approval => return result,
            Err(_) = animate() => (),
        }
        // 终端断开时停止动画，不影响批准请求，也不再尝试重绘。
        approval.await
    }
}

// 由动画 future 持有；取消、完成或写入失败时均在输出结果前清行。
struct Spinner;

impl Drop for Spinner {
    fn drop(&mut self) {
        // 挂断后 stderr 可能已不可写，析构期间只能尽力恢复。
        draw(format_args!("\r\x1b[2K\x1b[?25h")).ok();
    }
}

fn draw(frame: std::fmt::Arguments<'_>) -> io::Result<()> {
    let mut stderr = io::stderr().lock();
    stderr.write_fmt(frame)?;
    stderr.flush()
}

async fn animate() -> io::Result<()> {
    let _spinner = Spinner;
    // 留出右边距，避免 40 列终端自动换行后只能清掉末行。
    draw(format_args!(
        "\x1b[?25l\x1b[36m⠋\x1b[0m Waiting for approval (Ctrl-C: stop)"
    ))?;
    loop {
        for frame in "⠙⠹⠸⠼⠴⠦⠧⠇⠏⠋".chars() {
            tokio::time::sleep(Duration::from_millis(100)).await;
            draw(format_args!("\r\x1b[36m{frame}\x1b[0m"))?;
        }
    }
}
