use windows_sys::Win32::System::Console::{
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE,
};

pub(super) fn stderr_supports_vt() -> bool {
    let mut mode = 0;
    // SAFETY: 标准错误句柄归进程所有；只读取模式，不修改调用方的控制台配置。
    unsafe {
        GetConsoleMode(GetStdHandle(STD_ERROR_HANDLE), &mut mode) != 0
            && mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0
    }
}
