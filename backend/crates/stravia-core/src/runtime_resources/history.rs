use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Readings, ResourceInfo, ResourcePoint, ResourceRange, ResourceSnapshot, SAMPLE_MS};

const MINUTE: i64 = 60_000;
const HOUR: i64 = MINUTE * 60;
const DAY: Window = Window {
    file: "resources-day-v1.ring",
    interval: MINUTE,
    slots: 24 * 60,
};
const MONTH: Window = Window {
    file: "resources-month-v1.ring",
    interval: 15 * MINUTE,
    slots: 30 * 24 * 4,
};

#[derive(Default)]
pub(super) struct History {
    info: ResourceInfo,
    hour: VecDeque<(i64, Readings)>,
    day: VecDeque<Bucket>,
    month: VecDeque<Bucket>,
}

impl History {
    pub(super) fn load(dir: &Path, now: i64) -> Self {
        Self {
            day: DAY.load(dir, now),
            month: MONTH.load(dir, now),
            ..Self::default()
        }
    }

    pub(super) fn record(
        &mut self,
        at: i64,
        info: ResourceInfo,
        readings: Readings,
    ) -> Option<Checkpoint> {
        // 在分钟切换前保存两个窗口的进度。未结束的 15 分钟桶也保留每项独立的计数。
        let checkpoint = if self.day.back().is_some_and(|b| b.at < DAY.start(at)) {
            self.checkpoint()
        } else {
            None
        };
        self.info = info;
        while self.hour.back().is_some_and(|&(time, _)| time >= at) {
            self.hour.pop_back();
        }
        while self
            .hour
            .front()
            .is_some_and(|&(time, _)| time <= at - HOUR)
        {
            self.hour.pop_front();
        }
        self.hour.push_back((at, readings));
        DAY.record(&mut self.day, at, readings);
        MONTH.record(&mut self.month, at, readings);
        checkpoint
    }

    pub(super) fn checkpoint(&self) -> Option<Checkpoint> {
        Some(Checkpoint(*self.day.back()?, *self.month.back()?))
    }

    pub(super) fn snapshot(&self, range: ResourceRange) -> Option<ResourceSnapshot> {
        let &(sampled_at, current) = self.hour.back()?;
        let (interval_ms, points) = match range {
            ResourceRange::Hour => (
                SAMPLE_MS,
                series(
                    SAMPLE_MS,
                    self.hour.iter().map(|&(at, avg)| ResourcePoint {
                        at,
                        avg,
                        peak: None,
                    }),
                ),
            ),
            ResourceRange::Day => (
                DAY.interval,
                series(DAY.interval, self.day.iter().map(Bucket::point)),
            ),
            ResourceRange::Month => (
                MONTH.interval,
                series(MONTH.interval, self.month.iter().map(Bucket::point)),
            ),
        };
        Some(ResourceSnapshot {
            info: self.info.clone(),
            version: env!("CARGO_PKG_VERSION"),
            interval_ms,
            sampled_at,
            current,
            points,
        })
    }
}

// 只在已有点之间标出停机缺口；小时原始采样允许半个周期的调度抖动。
fn series(
    interval: i64,
    samples: impl ExactSizeIterator<Item = ResourcePoint>,
) -> Vec<ResourcePoint> {
    let mut points = Vec::with_capacity(samples.len());
    let mut next = None;
    for point in samples {
        if let Some(mut at) = next {
            while at + interval / 2 < point.at {
                points.push(ResourcePoint {
                    at,
                    avg: Readings::default(),
                    peak: point.peak.map(|_| Readings::default()),
                });
                at += interval;
            }
        }
        next = Some(point.at + interval);
        points.push(point);
    }
    points
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct Metric {
    sum: f64,
    peak: f64,
    count: u32,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct Bucket {
    at: i64,
    metrics: [Metric; 10],
}

impl Bucket {
    fn point(&self) -> ResourcePoint {
        let avg = self
            .metrics
            .map(|m| (m.count != 0).then(|| m.sum / f64::from(m.count)));
        let peak = self.metrics.map(|m| (m.count != 0).then_some(m.peak));
        ResourcePoint {
            at: self.at,
            avg: Readings::from_values(avg),
            peak: Some(Readings::from_values(peak)),
        }
    }
}

pub(super) struct Checkpoint(Bucket, Bucket);

impl Checkpoint {
    pub(super) fn save(self, dir: &Path) {
        if let Err(error) = std::fs::create_dir_all(dir) {
            tracing::warn!(%error, "cannot create resource diagnostics directory");
            return;
        }
        for (window, bucket) in [(DAY, self.0), (MONTH, self.1)] {
            if let Err(error) = window.save(dir, &bucket) {
                tracing::warn!(%error, file = window.file, "cannot persist runtime resource history");
            }
        }
    }
}

struct Window {
    file: &'static str,
    interval: i64,
    slots: i64,
}

// 固定槽位按时间取模，每分钟只覆盖两个 1 KiB 槽；校验和隔离异常退出造成的半写。
const SLOT_BYTES: usize = 1024;
const HASH_BYTES: usize = 32;

impl Window {
    fn start(&self, at: i64) -> i64 {
        at - at.rem_euclid(self.interval)
    }

    fn slot(&self, at: i64) -> i64 {
        at.div_euclid(self.interval).rem_euclid(self.slots)
    }

    fn record(&self, buckets: &mut VecDeque<Bucket>, at: i64, readings: Readings) {
        let start = self.start(at);
        // 时钟回拨时不让未来的桶混入历史。
        while buckets.back().is_some_and(|b| b.at > start) {
            buckets.pop_back();
        }
        while buckets
            .front()
            .is_some_and(|b| b.at <= start - self.slots * self.interval)
        {
            buckets.pop_front();
        }
        if buckets.back().is_none_or(|b| b.at != start) {
            buckets.push_back(Bucket {
                at: start,
                ..Bucket::default()
            });
        }
        let bucket = buckets.back_mut().expect("active bucket");
        for (metric, value) in bucket.metrics.iter_mut().zip(readings.values()) {
            if let Some(value) = value {
                metric.sum += value;
                metric.peak = metric.peak.max(value);
                metric.count += 1;
            }
        }
    }

    fn save(&self, dir: &Path, bucket: &Bucket) -> io::Result<()> {
        let mut slot = [b' '; SLOT_BYTES];
        let (hash, payload) = slot.split_at_mut(HASH_BYTES);
        serde_json::to_writer(&mut *payload, bucket)?;
        hash.copy_from_slice(&Sha256::digest(payload));
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(self.file))?;
        file.seek(SeekFrom::Start(
            self.slot(bucket.at) as u64 * SLOT_BYTES as u64,
        ))?;
        file.write_all(&slot)
    }

    fn load(&self, dir: &Path, now: i64) -> VecDeque<Bucket> {
        let mut buckets = VecDeque::new();
        if let Err(error) = self.read(dir, now, &mut buckets)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, file = self.file, "cannot load runtime resource history");
        }
        buckets.make_contiguous().sort_unstable_by_key(|b| b.at);
        buckets
    }

    fn read(&self, dir: &Path, now: i64, buckets: &mut VecDeque<Bucket>) -> io::Result<()> {
        let file = File::open(dir.join(self.file))?;
        let slots = self
            .slots
            .min((file.metadata()?.len() / SLOT_BYTES as u64) as i64);
        let mut reader = BufReader::new(file);
        let mut slot = [0; SLOT_BYTES];
        let mut invalid = 0;
        for index in 0..slots {
            reader.read_exact(&mut slot)?;
            if slot == [0; SLOT_BYTES] {
                continue;
            }
            let (hash, payload) = slot.split_at(HASH_BYTES);
            if hash != &Sha256::digest(payload)[..] {
                invalid += 1;
                continue;
            }
            let Ok(bucket) = serde_json::from_slice::<Bucket>(payload) else {
                invalid += 1;
                continue;
            };
            if self.slot(bucket.at) == index
                && bucket.at <= now
                && bucket.at > now - self.slots * self.interval
            {
                buckets.push_back(bucket);
            }
        }
        if invalid > 0 {
            tracing::warn!(
                invalid,
                file = self.file,
                "ignored corrupt runtime resource history slots"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
