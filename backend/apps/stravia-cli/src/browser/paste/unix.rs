use rustix::termios::{
    self, LocalModes, OptionalActions, QueueSelector, SpecialCodeIndex, Termios,
};
use std::{
    io::{self, Write},
    os::fd::{AsFd, OwnedFd},
};
use tokio::io::{Interest, unix::AsyncFd};

pub(super) struct Terminal {
    stdin: AsyncFd<OwnedFd>,
    original: Termios,
}

impl Terminal {
    pub(super) fn hide() -> io::Result<Self> {
        let fd = io::stdin().as_fd().try_clone_to_owned()?;
        // SAFETY: AsyncFd 独占此 OwnedFd，注销之前不会关闭或替换描述符。
        let stdin = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?;
        let original = termios::tcgetattr(stdin.get_ref())?;
        let mut hidden = original.clone();
        // 即使就绪通知已过期，read 也立即返回。保留 ISIG，让 Ctrl-C 走登录的统一取消路径。
        hidden
            .local_modes
            .remove(LocalModes::ECHO | LocalModes::ECHONL | LocalModes::ICANON);
        hidden.special_codes[SpecialCodeIndex::VMIN] = 0;
        hidden.special_codes[SpecialCodeIndex::VTIME] = 0;
        termios::tcsetattr(stdin.get_ref(), OptionalActions::Now, &hidden)?;
        Ok(Self { stdin, original })
    }

    pub(super) async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut ready = self.stdin.readable().await?;
            match rustix::io::read(self.stdin.get_ref(), &mut *buf) {
                Ok(0) | Err(rustix::io::Errno::AGAIN) => ready.clear_ready(),
                Ok(n) => return Ok(n),
                Err(err) => return Err(err.into()),
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // 先在关闭回显的状态下清空输入缓冲（Linux 上 TCSAFLUSH 会先恢复 ECHO，
        // 且只清行规程而不清 PTY flip buffer，可能把未提交的粘贴回显并遗留给 shell）。
        if termios::tcflush(self.stdin.get_ref(), QueueSelector::IFlush).is_err() {
            writeln!(
                io::stderr(),
                "warning: Cannot clear pending terminal input."
            )
            .ok();
        }
        if termios::tcsetattr(self.stdin.get_ref(), OptionalActions::Flush, &self.original).is_err()
        {
            writeln!(
                io::stderr(),
                "warning: Cannot restore terminal settings. Run `stty sane`."
            )
            .ok();
        }
    }
}
