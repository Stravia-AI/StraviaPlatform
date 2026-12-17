//! 整机与当前服务在同一时钟上取样。只刷新自身 PID，不枚举进程树。

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Instant;

use sysinfo::{MemoryRefreshKind, Networks, Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use super::{Readings, ResourceInfo};

// 分设备求差再相加：新接入的设备不能把开机以来的累计量变成一次尖峰。
type Counters = [u64; 2];
type Devices = HashMap<OsString, Counters>;

#[derive(Default)]
struct Baseline {
    disk: Devices,
    network: Devices,
    process: Option<Counters>,
}

pub(super) struct Sampler {
    info: ResourceInfo,
    data_dir: PathBuf,
    pid: Option<Pid>,
    system: Option<System>,
    networks: Option<Networks>,
    #[cfg(not(target_os = "linux"))]
    disks: Option<sysinfo::Disks>,
    started: Instant,
    previous: Option<Instant>,
    counters: Baseline,
}

fn available<T, E: std::fmt::Display>(result: Result<T, E>, metric: &'static str) -> Option<T> {
    result
        .map_err(|error| tracing::debug!(%error, metric, "runtime metric unavailable"))
        .ok()
}

impl Sampler {
    pub(super) fn new(data_dir: &Path) -> Self {
        Self {
            info: ResourceInfo {
                hostname: available(System::host_name(), "hostname"),
                os: available(System::long_os_version().or_else(|_| System::name()), "os"),
                container: container(),
                ..Default::default()
            },
            data_dir: data_dir.to_owned(),
            pid: available(sysinfo::get_current_pid(), "pid"),
            system: available(System::new(), "system"),
            networks: available(Networks::new(), "network"),
            #[cfg(not(target_os = "linux"))]
            disks: available(sysinfo::Disks::new(), "disks"),
            started: Instant::now(),
            previous: None,
            counters: Baseline::default(),
        }
    }

    pub(super) fn sample(&mut self) -> (ResourceInfo, Readings) {
        let now = Instant::now();
        let elapsed = self.previous.replace(now).map(|at| now.duration_since(at));
        let seconds = elapsed.unwrap_or_default().as_secs_f64();
        let mut readings = Readings::default();
        let mut current = Baseline::default();
        self.info.uptime_secs = self.started.elapsed().as_secs();
        if let Some(system) = &mut self.system {
            system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
            system.refresh_cpu_usage();
            let cpus = system.cpus().len();
            self.info.logical_cpus = cpus;
            let ready =
                cpus != 0 && elapsed.is_some_and(|t| t >= sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
            if ready {
                readings.host_cpu_percent = cpu_percent(system.global_cpu_usage(), 1);
            }
            if system.total_memory() > 0 {
                self.info.memory_total_bytes = Some(system.total_memory());
                readings.host_memory_bytes = Some(system.used_memory() as f64);
            }
            if let Some(pid) = self.pid {
                let refresh = ProcessRefreshKind::nothing()
                    .without_tasks()
                    .with_cpu()
                    .with_memory();
                #[cfg(not(target_os = "linux"))]
                let refresh = refresh.with_disk_usage();
                let refreshed = system.refresh_processes_specifics(
                    ProcessesToUpdate::Some(&[pid]),
                    true,
                    refresh,
                );
                if refreshed > 0
                    && let Some(process) = system.process(pid)
                {
                    self.info.uptime_secs = process.run_time();
                    if ready {
                        readings.service_cpu_percent = cpu_percent(process.cpu_usage(), cpus);
                    }
                    readings.service_memory_bytes =
                        (process.memory() > 0).then(|| process.memory() as f64);
                    #[cfg(not(target_os = "linux"))]
                    {
                        let io = process.disk_usage();
                        current.process = Some([io.total_read_bytes, io.total_written_bytes]);
                    }
                }
            }
        }
        if let Some(networks) = &mut self.networks {
            networks.refresh(true);
            for (name, net) in networks.iter() {
                let ips = net.ip_networks();
                if loopback(name) || (!ips.is_empty() && ips.iter().all(|ip| ip.addr.is_loopback()))
                {
                    continue;
                }
                current.network.insert(
                    name.clone(),
                    [net.total_received(), net.total_transmitted()],
                );
            }
        }
        self.info.data_disk_available_bytes = self.disk_usage(&mut current);
        [readings.host_read_bps, readings.host_write_bps] =
            device_rates(&self.counters.disk, &current.disk, seconds);
        [readings.host_rx_bps, readings.host_tx_bps] =
            device_rates(&self.counters.network, &current.network, seconds);
        [readings.service_read_bps, readings.service_write_bps] =
            rates(self.counters.process.zip(current.process), seconds);
        self.counters = current;
        (self.info.clone(), readings)
    }

    #[cfg(target_os = "linux")]
    fn disk_usage(&self, current: &mut Baseline) -> Option<u64> {
        // /sys/block 只列整盘；要求有底层设备，排除分区、loop、dm 和软件 RAID 等重复层。
        if let Some(disks) = available(std::fs::read_dir("/sys/block"), "block devices") {
            for entry in disks.filter_map(|e| available(e, "block device")) {
                let path = entry.path();
                if !path.join("device").exists() {
                    continue;
                }
                if let Some(content) =
                    available(std::fs::read_to_string(path.join("stat")), "block stats")
                    && let Some(values) = block_bytes(&content)
                {
                    current.disk.insert(entry.file_name(), values);
                }
            }
        }
        // 读取存储层字节而非 rchar/wchar（后者还包含 socket 与缓存）。
        if let Some(content) = available(std::fs::read_to_string("/proc/self/io"), "process io") {
            let field = |key| {
                content
                    .lines()
                    .find_map(|line| line.strip_prefix(key)?.trim().parse().ok())
            };
            current.process = field("read_bytes:")
                .zip(field("write_bytes:"))
                .map(|(r, w)| [r, w]);
        }
        // 直接查询数据目录，覆盖 bind mount、容器 overlay 和多设备文件系统。
        let stat = available(rustix::fs::statvfs(&self.data_dir), "data disk")?;
        stat.f_bavail.checked_mul(stat.f_frsize)
    }

    #[cfg(not(target_os = "linux"))]
    fn disk_usage(&mut self, current: &mut Baseline) -> Option<u64> {
        let disks = self.disks.as_mut()?;
        disks.refresh_specifics(
            true,
            sysinfo::DiskRefreshKind::nothing()
                .with_storage()
                .with_io_usage(),
        );
        let mut ids = std::collections::HashSet::new();
        let mut best = None;
        for disk in disks.iter() {
            let mount = disk.mount_point();
            #[cfg(windows)]
            let contains_data = {
                let path = self.data_dir.to_string_lossy();
                let path = path.strip_prefix(r"\\?\").unwrap_or(&path);
                Path::new(&path.to_ascii_lowercase())
                    .starts_with(mount.as_os_str().to_ascii_lowercase())
            };
            #[cfg(not(windows))]
            let contains_data = self.data_dir.starts_with(mount);
            if contains_data && best.is_none_or(|(len, _)| mount.as_os_str().len() > len) {
                best = Some((
                    mount.as_os_str().len(),
                    (disk.total_space() > 0).then(|| disk.available_space()),
                ));
            }
            // APFS 系统卷会重复报告同一物理盘的读写量。
            if (cfg!(target_os = "macos") && mount.starts_with("/System/Volumes"))
                || disk.id().is_some_and(|id| !ids.insert(id))
            {
                continue;
            }
            let io = disk.usage();
            let counters = [io.total_read_bytes, io.total_written_bytes];
            if counters != [0, 0] {
                current.disk.insert(mount.as_os_str().to_owned(), counters);
            }
        }
        best.and_then(|(_, available)| available)
    }
}

#[cfg(target_os = "linux")]
fn block_bytes(stat: &str) -> Option<Counters> {
    // 内核统计的第 3、7 项为 512 字节扇区数量，与设备逻辑扇区大小无关。
    let mut fields = stat.split_ascii_whitespace();
    let mut sectors = |index| fields.nth(index)?.parse::<u64>().ok()?.checked_mul(512);
    Some([sectors(2)?, sectors(3)?])
}

fn cpu_percent(raw: f32, cpus: usize) -> Option<f64> {
    // sysinfo 进程 CPU 以单核为 100%，整机值已经归一化。
    let percent = f64::from(raw) / cpus as f64;
    percent.is_finite().then(|| percent.clamp(0.0, 100.0))
}

fn device_rates(previous: &Devices, current: &Devices, seconds: f64) -> [Option<f64>; 2] {
    rates(
        current
            .iter()
            .filter_map(|(id, &value)| Some((*previous.get(id)?, value))),
        seconds,
    )
}

fn rates(pairs: impl IntoIterator<Item = (Counters, Counters)>, seconds: f64) -> [Option<f64>; 2] {
    let mut sums = [None; 2];
    if seconds > 0.0 {
        for (before, after) in pairs {
            for i in 0..2 {
                if let Some(delta) = after[i].checked_sub(before[i]) {
                    *sums[i].get_or_insert(0.0) += delta as f64 / seconds;
                }
            }
        }
    }
    sums
}

fn loopback(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    name.strip_prefix("lo")
        .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()))
        || (cfg!(windows) && name.to_ascii_lowercase().contains("loopback"))
}

fn container() -> bool {
    #[cfg(target_os = "linux")]
    {
        if Path::new("/.dockerenv").exists()
            || Path::new("/run/.containerenv").exists()
            || std::env::var_os("container").is_some_and(|v| !v.is_empty())
        {
            return true;
        }
        if let Some(groups) = available(
            std::fs::read_to_string("/proc/self/cgroup"),
            "control groups",
        ) && groups.split('/').any(|group| {
            [
                "docker",
                "kubepods",
                "libpod",
                "lxc",
                "cri-containerd",
                "crio",
            ]
            .iter()
            .any(|prefix| {
                group == *prefix
                    || group
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with(['-', '.']))
            })
        }) {
            return true;
        }
    }
    std::env::var_os("KUBERNETES_SERVICE_HOST").is_some_and(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_cpu_uses_the_same_capacity_as_the_host() {
        assert_eq!(cpu_percent(200.0, 8), Some(25.0));
        assert_eq!(cpu_percent(900.0, 8), Some(100.0));
        assert_eq!(cpu_percent(50.0, 0), None);
        assert_eq!(cpu_percent(f32::NAN, 4), None);
    }

    #[test]
    fn rate_ignores_hotplug_and_preserves_missing_or_reset_counters() {
        let before = Devices::from([("sda".into(), [500, 200])]);
        let after = Devices::from([("sda".into(), [100, 700]), ("sdb".into(), [99999, 99999])]);
        assert_eq!(device_rates(&before, &after, 5.0), [None, Some(100.0)]);
        assert_eq!(device_rates(&after, &after, 5.0), [Some(0.0), Some(0.0)]);
        assert_eq!(device_rates(&before, &after, 0.0), [None, None]);
        assert_eq!(device_rates(&Devices::new(), &after, 5.0), [None, None]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sector_counts_are_not_operation_counts() {
        assert_eq!(
            block_bytes("100 0 200 1 100 0 400 1 0 0 0"),
            Some([102400, 204800])
        );
        assert_eq!(block_bytes("100 0 200 1"), None);
    }

    #[test]
    fn first_sample_has_no_fabricated_rates() {
        let dir = tempfile::tempdir().unwrap();
        let (_, first) = Sampler::new(dir.path()).sample();
        assert!(first.host_cpu_percent.is_none());
        assert!(first.service_cpu_percent.is_none());
        assert!(first.host_read_bps.is_none());
        assert!(first.service_write_bps.is_none());
        assert!(first.host_rx_bps.is_none());
    }
}
