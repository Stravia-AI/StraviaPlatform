//! 残留进程只在内核身份、启动时间、命令行和 PGDATA 均吻合时才可接管。
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

pub(super) fn verify(pid: u32, bin: &Path, data: &Path) -> Result<()> {
    let exe = bin.join("postgres").canonicalize()?;
    let data = data.canonicalize()?;
    let started = fs::read_to_string(data.join("postmaster.pid"))?
        .lines()
        .nth(2)
        .context("missing PostgreSQL start time")?
        .parse::<u64>()?;
    let process_start = verify_process(pid, &exe, &data)?;
    // PID 文件以秒为单位。允许内核取整和 postmaster 进入初始化的少量差异。
    ensure!(
        started.abs_diff(process_start) <= 5,
        "refusing to stop reused PostgreSQL PID"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn verify_process(pid: u32, exe: &Path, data: &Path) -> Result<u64> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let proc = Path::new("/proc").join(pid.to_string());
    ensure!(
        fs::read_link(proc.join("exe"))? == exe && fs::read_link(proc.join("cwd"))? == data,
        "refusing to stop unrelated process"
    );
    let cmd = fs::read(proc.join("cmdline"))?;
    let mut args = cmd
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|arg| Path::new(OsStr::from_bytes(arg)));
    ensure!(
        args.next().and_then(|p| p.canonicalize().ok()).as_deref() == Some(exe)
            && args.next() == Some(Path::new("-D"))
            && args.next().and_then(|p| p.canonicalize().ok()).as_deref() == Some(data)
            && args.next().is_none(),
        "refusing to stop unrelated process"
    );
    let boot = fs::read_to_string("/proc/stat")?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))
        .context("missing Linux boot time")?
        .parse::<u64>()?;
    let stat = fs::read_to_string(proc.join("stat"))?;
    // comm 可包含空格和右括号，最后一个右括号之后从字段 3 开始计数；starttime 是字段 22。
    let ticks = stat
        .rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().nth(19))
        .context("missing Linux process start time")?
        .parse::<u64>()?;
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    ensure!(hz > 0, "invalid Linux clock rate");
    Ok(boot + ticks / (hz as u64))
}

#[cfg(target_os = "macos")]
fn verify_process(pid: u32, exe: &Path, data: &Path) -> Result<u64> {
    use std::{ffi::OsStr, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let pid = pid as i32;
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let mut vnode = MaybeUninit::<libc::proc_vnodepathinfo>::uninit();
    let mut bsd = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let vnode_len = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
    let bsd_len = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // 只有返回完整结构时才读取固定长度的路径字段。
    unsafe {
        ensure!(
            libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) > 0
                && libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDVNODEPATHINFO,
                    0,
                    vnode.as_mut_ptr().cast(),
                    vnode_len
                ) == vnode_len
                && libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    bsd.as_mut_ptr().cast(),
                    bsd_len
                ) == bsd_len,
            "cannot verify PostgreSQL process"
        );
    }
    let vnode = unsafe { vnode.assume_init() };
    let cwd: Vec<_> = vnode
        .pvi_cdir
        .vip_path
        .into_iter()
        .flatten()
        .take_while(|b| *b != 0)
        .map(|b| b as u8)
        .collect();
    path.truncate(
        path.iter()
            .position(|b| *b == 0)
            .context("invalid process path")?,
    );
    ensure!(
        Path::new(OsStr::from_bytes(&path)).canonicalize()? == exe
            && Path::new(OsStr::from_bytes(&cwd)).canonicalize()? == data,
        "refusing to stop unrelated process"
    );
    let out = std::process::Command::new("/bin/ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "command="])
        .output()?;
    let (cmd, dir) = std::str::from_utf8(&out.stdout)?
        .trim_end_matches('\n')
        .split_once(" -D ")
        .context("invalid PostgreSQL arguments")?;
    ensure!(
        out.status.success()
            && Path::new(cmd).canonicalize()? == exe
            && Path::new(dir).canonicalize()? == data,
        "refusing to stop unrelated process"
    );
    Ok(unsafe { bsd.assume_init() }.pbi_start_tvsec)
}
