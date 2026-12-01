//! Live cgroup v2 diagnostics for the shared agents' slice.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use aether_core::agent_slice::AGENT_SLICE;

const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
const PROBE_BUDGET: Duration = Duration::from_secs(1);
// Ten percent of recent time stalled warrants attention for a shared slice.
const HIGH_PSI_AVG10: f64 = 10.0;

/// Report a growing memory.high event count or high slice memory PSI.
pub async fn probe_agent_slice_memory_pressure() -> Result<Option<String>, String> {
    tokio::time::timeout(PROBE_BUDGET, async {
        let group =
            super::linux::systemctl(&["show", AGENT_SLICE, "-p", "ControlGroup", "--value"])
                .await?;
        let Some(path) = cgroup_path(group.trim())? else {
            return Ok(None);
        };
        sample(&path).await
    })
    .await
    .map_err(|_| format!("slice memory probe did not answer in {PROBE_BUDGET:?}"))?
}

fn cgroup_path(group: &str) -> Result<Option<PathBuf>, String> {
    if group.is_empty() {
        return Ok(None);
    }
    let relative = Path::new(group).strip_prefix("/").ok();
    let Some(relative) = relative.filter(|path| {
        path.file_name().is_some_and(|name| name == AGENT_SLICE)
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
    }) else {
        return Err(format!("invalid ControlGroup for {AGENT_SLICE}: {group:?}"));
    };
    Ok(Some(Path::new("/sys/fs/cgroup").join(relative)))
}

async fn sample(path: &Path) -> Result<Option<String>, String> {
    assert!(path.is_absolute());
    assert_eq!(path.file_name(), Some(AGENT_SLICE.as_ref()));
    let Some(limit) = read(path, "memory.high").await? else {
        return Ok(None);
    };
    if limit.trim() == "max" {
        return Ok(None);
    }
    limit
        .trim()
        .parse::<u64>()
        .map_err(|error| format!("invalid memory.high: {error}"))?;
    let pressure = read(path, "memory.pressure").await?;
    if let Some(high) = pressure.as_deref().and_then(high_pressure) {
        return Ok(Some(high));
    }
    let Some(before) = read(path, "memory.events").await? else {
        return Ok(None);
    };
    tokio::time::sleep(SAMPLE_INTERVAL).await;
    let after = read(path, "memory.events").await?;
    Ok(after
        .as_deref()
        .and_then(|after| growing_high(&before, after)))
}

async fn read(path: &Path, file: &str) -> Result<Option<String>, String> {
    let path = path.join(file);
    match tokio::fs::read_to_string(path).await {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot read {file}: {error}")),
    }
}

fn growing_high(before: &str, after: &str) -> Option<String> {
    fn high(events: &str) -> Option<u64> {
        events.lines().find_map(|line| {
            let mut fields = line.split_whitespace();
            if fields.next()? == "high" {
                return fields.next()?.parse().ok();
            }
            None
        })
    }
    let before = high(before)?;
    let after = high(after)?;
    let increase = after.checked_sub(before)?;
    (increase > 0).then(|| {
        format!("MemoryHigh throttling (memory.events high increased by {increase} to {after})")
    })
}

fn high_pressure(pressure: &str) -> Option<String> {
    for kind in ["full", "some"] {
        let average = pressure.lines().find_map(|line| {
            let mut fields = line.split_whitespace();
            if fields.next()? != kind {
                return None;
            }
            fields
                .find_map(|field| field.strip_prefix("avg10="))?
                .parse::<f64>()
                .ok()
        });
        if let Some(average) = average.filter(|value| (HIGH_PSI_AVG10..=100.0).contains(value)) {
            return Some(format!(
                "high slice memory pressure (PSI {kind} avg10={average:.2}% with MemoryHigh set)"
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_growing_high_events_but_ignores_history_and_resets() {
        let baseline = "low 4\nhigh 11982185\nmax 0\n";
        let increased = "low 4\nhigh 11982200\nmax 0\n";
        assert_eq!(
            growing_high(baseline, increased).as_deref(),
            Some("MemoryHigh throttling (memory.events high increased by 15 to 11982200)")
        );
        assert_eq!(growing_high(baseline, baseline), None);
        assert_eq!(growing_high(increased, baseline), None);
        assert_eq!(growing_high("low 4\n", increased), None);
    }

    #[test]
    fn reports_high_recent_psi_and_prefers_full_stalls() {
        let pressure = "some avg10=94.00 avg60=80.10 avg300=50.73 total=92000000\n\
             full avg10=92.00 avg60=71.11 avg300=41.20 total=82000000\n";
        assert_eq!(
            high_pressure(pressure).as_deref(),
            Some("high slice memory pressure (PSI full avg10=92.00% with MemoryHigh set)")
        );
        assert_eq!(
            high_pressure("some avg10=10.00\nfull avg10=0.00\n").as_deref(),
            Some("high slice memory pressure (PSI some avg10=10.00% with MemoryHigh set)")
        );
        assert_eq!(
            high_pressure("some avg10=9.99 avg60=75.00\nfull avg10=NaN\n"),
            None
        );
        assert_eq!(high_pressure("full avg10=101.00\n"), None);
    }

    #[test]
    fn accepts_only_the_agents_slice_cgroup() {
        assert_eq!(
            cgroup_path("/user.slice/aether.slice/aether-agents.slice").unwrap(),
            Some(PathBuf::from(
                "/sys/fs/cgroup/user.slice/aether.slice/aether-agents.slice"
            ))
        );
        assert_eq!(cgroup_path("").unwrap(), None);
        assert!(cgroup_path("/user.slice/../aether-agents.slice").is_err());
        assert!(cgroup_path("//").is_err());
        assert!(cgroup_path("aether-agents.slice").is_err());
    }

    #[tokio::test]
    async fn samples_a_limited_slice_and_skips_an_unlimited_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AGENT_SLICE);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("memory.high"), "8589934592\n").unwrap();
        std::fs::write(path.join("memory.pressure"), "full avg10=92.00\n").unwrap();
        assert_eq!(
            sample(&path).await.unwrap().as_deref(),
            Some("high slice memory pressure (PSI full avg10=92.00% with MemoryHigh set)")
        );
        std::fs::write(path.join("memory.high"), "max\n").unwrap();
        assert_eq!(sample(&path).await.unwrap(), None);
    }
}
