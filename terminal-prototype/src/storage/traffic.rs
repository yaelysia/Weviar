use chrono::DateTime;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

const MAX_VALUE: u64 = (1 << 53) - 1;

fn network_bytes(stats: &Value) -> Option<u64> {
    let mut bytes = stats.get("bytes")?.as_u64().filter(|n| *n <= MAX_VALUE)?;
    for key in ["serverSideCopyBytes", "serverSideMoveBytes"] {
        bytes = bytes.saturating_sub(stats[key].as_u64().unwrap_or(0));
    }
    // A short segment may need the same bytes again. Progress reflects the
    // current staged file, traffic includes bytes discarded on previous tries.
    bytes.checked_add(stats["retryBytes"].as_u64().unwrap_or(0))?
        .checked_add(stats["pendingAssistanceBytes"].as_u64().unwrap_or(0)).filter(|n| *n <= MAX_VALUE)
}

#[derive(Debug, Default, Serialize)]
pub struct TrafficDelta {
    pub offset: u64,
    pub attempt_base: u64,
    /// None when the appended region contains no new valid measurement.
    pub count: Option<u64>,
    pub speed: Option<u64>,
    pub buckets: BTreeMap<i64, u64>,
    pub uncertain: bool,
}

/// Scan only appended complete records. A detached worker finishing its copy
/// can also measure a final valid JSON record without a trailing newline.
pub fn scan(
    file: impl Read + Seek,
    offset: u64,
    previous: Option<u64>,
    created: f64,
    now: f64,
    finished: bool,
) -> io::Result<TrafficDelta> {
    scan_attempt(file, offset, previous, created, now, finished, 0)
}

pub(super) fn scan_attempt(
    mut file: impl Read + Seek, offset:u64, previous:Option<u64>,
    created:f64, now:f64, finished:bool, attempt_base:u64,
) -> io::Result<TrafficDelta> {
    file.seek(SeekFrom::Start(offset))?;
    let mut stream = BufReader::new(file);
    let mut result = TrafficDelta {
        offset, attempt_base,
        ..Default::default()
    };
    let mut high_water = previous.unwrap_or(0);
    let mut line = Vec::new();
    loop {
        line.clear();
        let bytes = stream.read_until(b'\n', &mut line)?;
        if bytes == 0 || (!finished && line.last() != Some(&b'\n')) {
            break;
        }
        result.offset += bytes as u64;
        let Ok(event) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        // Rclone counters are process-local. A fall in a single process can
        // be progress rollback; only the launch marker starts another bill.
        if event["weviaCloudAttempt"].is_u64() {
            result.attempt_base = high_water;
            continue;
        }
        let stats = &event["stats"];
        let Some(count) = network_bytes(stats) else {
            continue;
        };
        // Older native logs may predate explicit process boundaries. A
        // reset alone cannot distinguish restart from a progress rollback.
        if count == 0 && high_water > result.attempt_base { result.uncertain = true; }
        let count = result.attempt_base.saturating_add(count);
        let delta = count.saturating_sub(high_water);
        high_water = high_water.max(count);
        result.count = Some(high_water);
        result.speed = stats["speed"]
            .as_f64()
            .filter(|rate| (0.0..=MAX_VALUE as f64).contains(rate))
            .map(|rate| rate as u64);
        if delta > 0 && !finished {
            let at = event["time"]
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok());
            let minute = match at {
                Some(t) => (t.timestamp() as f64).max(created).min(now),
                None => {
                    result.uncertain = true;
                    created
                }
            };
            *result
                .buckets
                .entry((minute / 60.0).floor() as i64)
                .or_default() += delta;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn private_tail_counts_during_reception_and_only_once_after_resolution() {
        use serde_json::json;
        for sample in [
            json!({"bytes":16,"pendingAssistanceBytes":4}),
            json!({"bytes":20,"assistedBytes":4}),
            json!({"bytes":16,"retryBytes":4}),
        ] {
            assert_eq!(network_bytes(&sample), Some(20));
        }
    }

    #[test]
    fn a_retried_partial_range_counts_input_even_when_progress_rolls_back() {
        let log = b"{\"stats\":{\"bytes\":48}}\n{\"stats\":{\"bytes\":32,\"retryBytes\":16}}\n{\"stats\":{\"bytes\":64,\"retryBytes\":16}}\n";
        let sample = scan(Cursor::new(log), 0, None, 0.0, 10.0, false).unwrap();
        assert_eq!(sample.count, Some(80));
    }

    #[test]
    fn incremental_stats_keep_partial_line_and_subtract_server_side_operations() {
        let first = b"{\"time\":\"1970-01-01T01:01:01.123456789+01:00\",\"stats\":{\"bytes\":100,\"serverSideCopyBytes\":10,\"serverSideMoveBytes\":9,\"speed\":5.9}}\n";
        let mut data = first.to_vec();
        data.extend_from_slice(b"{\"stats\":{\"bytes\":110}}");
        let a = scan(Cursor::new(&data), 0, None, 0.0, 300.0, false).unwrap();
        assert_eq!(
            (a.offset, a.count, a.speed),
            (first.len() as u64, Some(81), Some(5))
        );
        assert_eq!(a.buckets.get(&1), Some(&81));
        assert!(!a.uncertain);
        let final_sample = scan(Cursor::new(&data), 0, None, 0.0, 300.0, true).unwrap();
        assert_eq!(final_sample.count, Some(110));
        data.push(b'\n');
        let b = scan(Cursor::new(&data), a.offset, a.count, 0.0, 300.0, false).unwrap();
        assert_eq!(b.buckets.get(&0), Some(&29));
        assert_eq!(b.count, Some(110));
        assert!(b.uncertain);
    }
}
