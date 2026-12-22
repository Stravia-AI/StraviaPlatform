use std::{io, time::Duration};
use windows_sys::Win32::{Foundation::HANDLE, System::Console::*};

pub(super) struct Terminal {
    input: HANDLE,
    original: CONSOLE_MODE,
}

impl Terminal {
    pub(super) fn hide() -> io::Result<Self> {
        // SAFETY: 标准输入句柄归进程所有，GetConsoleMode 同时检查是否为有效控制台。
        unsafe {
            let input = GetStdHandle(STD_INPUT_HANDLE);
            let mut original = 0;
            if GetConsoleMode(input, &mut original) == 0 {
                return Err(io::Error::last_os_error());
            }
            let hidden =
                (original | ENABLE_PROCESSED_INPUT) & !(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT);
            if SetConsoleMode(input, hidden) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { input, original })
        }
    }

    pub(super) async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // 不使用按行阻塞的 ReadConsoleW。只消费当前队列中的事件，空闲时让出执行权。
        let mut events = [INPUT_RECORD::default(); 64];
        let mut count = 0;
        // SAFETY: 当前登录独占控制台输入，读取数量不超过 events 的容量。
        if unsafe { GetNumberOfConsoleInputEvents(self.input, &mut count) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if count == 0 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            return Ok(0);
        }
        let limit = count.min(events.len() as u32).min(buf.len() as u32);
        // SAFETY: events 可写且可容纳 limit 条记录，count 接收实际读取数量。
        if unsafe { ReadConsoleInputW(self.input, events.as_mut_ptr(), limit, &mut count) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut n = 0;
        for event in &events[..count as usize] {
            if u32::from(event.EventType) == KEY_EVENT {
                // SAFETY: 已核对事件类型，W 版本使用 UnicodeChar。
                let key = unsafe { event.Event.KeyEvent };
                let ch = unsafe { key.uChar.UnicodeChar };
                if key.bKeyDown != 0 && ch != 0 {
                    // 回调只含 ASCII。不能把非法字符截断成合法 URL 字节。
                    buf[n] = u8::try_from(ch).unwrap_or(0xff);
                    n += 1;
                }
            }
        }
        Ok(n)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // SAFETY: 句柄和模式均来自 hide，清空未提交事件后恢复原模式。
        unsafe {
            if FlushConsoleInputBuffer(self.input) == 0 {
                eprintln!("warning: Cannot clear pending console input.");
            }
            if SetConsoleMode(self.input, self.original) == 0 {
                eprintln!("warning: Cannot restore console input mode.");
            }
        }
    }
}
