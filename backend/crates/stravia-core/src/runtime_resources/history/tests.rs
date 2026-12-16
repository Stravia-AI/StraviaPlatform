use super::*;

fn cpu(value: f64) -> Readings {
    Readings {
        host_cpu_percent: Some(value),
        ..Readings::default()
    }
}

#[test]
fn independent_denominators_preserve_zeroes_peaks_and_missing_metrics() {
    let mut history = History::default();
    history.record(0, ResourceInfo::default(), cpu(0.0));
    history.record(
        SAMPLE_MS,
        ResourceInfo::default(),
        Readings {
            host_cpu_percent: Some(12.0),
            service_read_bps: Some(42.0),
            ..Readings::default()
        },
    );
    history.record(MINUTE, ResourceInfo::default(), cpu(3.0));

    let day = history.snapshot(ResourceRange::Day).unwrap();
    assert_eq!(day.points.len(), 2);
    let first = &day.points[0];
    assert_eq!(first.avg.host_cpu_percent, Some(6.0));
    assert_eq!(first.peak.unwrap().host_cpu_percent, Some(12.0));
    assert_eq!(first.avg.service_read_bps, Some(42.0));
    assert_eq!(first.avg.host_rx_bps, None);
    assert_eq!(first.peak.unwrap().host_rx_bps, None);
    let month = history.snapshot(ResourceRange::Month).unwrap();
    assert_eq!(month.points[0].avg.host_cpu_percent, Some(5.0));
    assert_eq!(month.points[0].peak.unwrap().host_cpu_percent, Some(12.0));
}

#[test]
fn restart_resumes_partial_buckets_but_not_raw_samples() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path().join("diagnostics");
    let mut history = History::default();
    history.record(0, ResourceInfo::default(), cpu(15.0));
    history.record(SAMPLE_MS, ResourceInfo::default(), cpu(0.0));
    history
        .record(MINUTE, ResourceInfo::default(), cpu(3.0))
        .unwrap()
        .save(&dir);
    history.checkpoint().unwrap().save(&dir);
    let mut restored = History::load(&dir, MINUTE + SAMPLE_MS);
    assert!(restored.snapshot(ResourceRange::Day).is_none());
    restored.record(MINUTE + SAMPLE_MS, ResourceInfo::default(), cpu(2.0));
    let hour = restored.snapshot(ResourceRange::Hour).unwrap();
    assert_eq!(hour.points.len(), 1);
    assert_eq!(hour.current.host_cpu_percent, Some(2.0));
    assert!(hour.points[0].peak.is_none());
    let day = restored.snapshot(ResourceRange::Day).unwrap();
    assert_eq!(day.points[0].avg.host_cpu_percent, Some(7.5));
    assert_eq!(day.points[1].avg.host_cpu_percent, Some(2.5));
    let month = restored.snapshot(ResourceRange::Month).unwrap();
    assert_eq!(month.points[0].avg.host_cpu_percent, Some(5.0));
    assert_eq!(month.points[0].peak.unwrap().host_cpu_percent, Some(15.0));
    Ok(())
}

#[test]
fn retention_excludes_exact_cutoff_in_memory_and_after_restart() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let mut history = History::default();
    history.record(0, ResourceInfo::default(), cpu(99.0));
    history.checkpoint().unwrap().save(root.path());
    history.record(HOUR, ResourceInfo::default(), cpu(4.0));
    assert_eq!(
        history.snapshot(ResourceRange::Hour).unwrap().points[0].at,
        HOUR
    );
    for (range, cutoff) in [
        (ResourceRange::Day, 24 * HOUR),
        (ResourceRange::Month, 30 * 24 * HOUR),
    ] {
        let mut restored = History::load(root.path(), cutoff);
        for series in [&mut history, &mut restored] {
            series.record(cutoff, ResourceInfo::default(), cpu(1.0));
            let snapshot = series.snapshot(range).unwrap();
            assert!(snapshot.points.iter().all(|p| p.at > 0));
            assert_eq!(
                snapshot.points.last().unwrap().avg.host_cpu_percent,
                Some(1.0)
            );
        }
    }
    Ok(())
}

#[test]
fn ring_wrap_and_damaged_slot_leave_chronological_gaps() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let mut history = History::default();
    let wrap = 24 * HOUR;
    for at in [0, wrap - 2 * MINUTE, wrap - MINUTE, wrap] {
        history.record(at, ResourceInfo::default(), cpu(5.0));
        history.checkpoint().unwrap().save(root.path());
    }
    let mut file = OpenOptions::new()
        .write(true)
        .open(root.path().join(DAY.file))?;
    file.seek(SeekFrom::End(-1))?;
    file.write_all(b"!")?;
    drop(file);
    let mut restored = History::load(root.path(), wrap + 2 * MINUTE);
    restored.record(wrap + 2 * MINUTE, ResourceInfo::default(), cpu(10.0));
    let day = restored.snapshot(ResourceRange::Day).unwrap();
    assert_eq!(day.points.len(), 5);
    assert_eq!(day.points[0].at, wrap - 2 * MINUTE);
    assert_eq!(day.points[1].avg.host_cpu_percent, None);
    assert_eq!(day.points[2].at, wrap);
    assert_eq!(day.points[2].avg.host_cpu_percent, Some(5.0));
    assert_eq!(day.points[3].peak.unwrap().host_cpu_percent, None);
    assert_eq!(day.points[4].avg.host_cpu_percent, Some(10.0));
    Ok(())
}
