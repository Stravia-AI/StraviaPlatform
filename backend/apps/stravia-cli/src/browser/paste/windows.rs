use std::{io, time::Duration};
use windows_sys::Win32::{
    Foundation::HANDLE,
    System::{
        Console::*,
        LibraryLoader::{GetModuleHandleA, GetProcAddress},
    },
};

// https://learn.microsoft.com/windows/console/readconsoleinputex
// 此 API 没有导入库。先查询事件再阻塞读取，会在其他控制台读者抢先消费时挂起。
type ReadConsoleInputExW =
    unsafe extern "system" fn(HANDLE, *mut INPUT_RECORD, u32, *mut u32, u16) -> i32;
const CONSOLE_READ_NOWAIT: u16 = 0x0002;

fn console_reader() -> io::Result<ReadConsoleInputExW> {
    // SAFETY: Kernel32 在进程存活期间始终加载，签名与上方文档的 W 版本一致。
    unsafe {
        let kernel = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
        if kernel.is_null() {
            return Err(io::Error::last_os_error());
        }
        let reader = GetProcAddress(kernel, c"ReadConsoleInputExW".as_ptr().cast())
            .ok_or_else(io::Error::last_os_error)?;
        Ok(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            ReadConsoleInputExW,
        >(reader))
    }
}

pub(super) struct Terminal {
    input: HANDLE,
    original: CONSOLE_MODE,
    reader: ReadConsoleInputExW,
    byte: u8,
    remaining: usize,
}

impl Terminal {
    pub(super) fn hide() -> io::Result<Self> {
        let reader = console_reader()?;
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
            Ok(Self {
                input,
                original,
                reader,
                byte: 0,
                remaining: 0,
            })
        }
    }

    pub(super) async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            let mut event = INPUT_RECORD::default();
            let mut count = 0;
            // SAFETY: event 和 count 均可写，一次仅取一条，空队列也立即返回。
            if unsafe { (self.reader)(self.input, &mut event, 1, &mut count, CONSOLE_READ_NOWAIT) }
                == 0
            {
                return Err(io::Error::last_os_error());
            }
            if count == 0 {
                tokio::time::sleep(Duration::from_millis(30)).await;
                return Ok(0);
            }
            if u32::from(event.EventType) == KEY_EVENT {
                // SAFETY: 已核对事件类型，W 版本使用 UnicodeChar。
                let key = unsafe { event.Event.KeyEvent };
                let ch = unsafe { key.uChar.UnicodeChar };
                if key.bKeyDown != 0 && ch != 0 {
                    self.byte = u8::try_from(ch).unwrap_or(0xff);
                    self.remaining = usize::from(key.wRepeatCount);
                }
            }
        }
        // 连续输入期间也允许取消或本机回跳；超出本次缓冲的重复字符留给下一轮。
        tokio::task::yield_now().await;
        let n = self.remaining.min(buf.len());
        buf[..n].fill(self.byte);
        self.remaining -= n;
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
