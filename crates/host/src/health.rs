//! Read-only Linux host counters in the deployed helper's v1 units.
mod gpu;
mod resources;

use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid Linux host counters")
}

fn cpu(line: &str) -> io::Result<(u64, u64)> {
    let mut fields = line.split_ascii_whitespace();
    if fields.next() != Some("cpu") {
        return Err(invalid());
    }
    let mut ticks = [0u64; 8];
    // Guest ticks (columns 9 and 10) are already included in user and nice.
    for tick in &mut ticks {
        *tick = fields
            .next()
            .and_then(|field| field.parse().ok())
            .ok_or_else(invalid)?;
    }
    let total = ticks
        .into_iter()
        .try_fold(0u64, u64::checked_add)
        .ok_or_else(invalid)?;
    Ok((total, ticks[3] + ticks[4]))
}

fn memory(text: &str) -> io::Result<(u64, u64)> {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key == name).then_some(value)
            })
            .map(|value| {
                let mut fields = value.split_ascii_whitespace();
                let kb = fields
                    .next()
                    .and_then(|number| number.parse::<u64>().ok())
                    .ok_or_else(invalid)?;
                if fields.next() != Some("kB") || fields.next().is_some() {
                    return Err(invalid());
                }
                kb.checked_mul(1024).ok_or_else(invalid)
            })
            .transpose()
    };
    let total = field("MemTotal")?.filter(|&n| n > 0).ok_or_else(invalid)?;
    let available = match field("MemAvailable")? {
        Some(available) => available,
        None => field("MemFree")?
            .unwrap_or(0)
            .saturating_add(field("Buffers")?.unwrap_or(0))
            .saturating_add(field("Cached")?.unwrap_or(0)),
    };
    Ok((total, total.saturating_sub(available)))
}

fn disk(path: &Path) -> io::Result<Value> {
    let disk = rustix::fs::statvfs(path)?;
    let to_bytes = |blocks: u64| blocks.checked_mul(disk.f_frsize).ok_or_else(invalid);
    Ok(
        json!({"path":path.to_string_lossy(),"total":to_bytes(disk.f_blocks)?,"used":to_bytes(disk.f_blocks.saturating_sub(disk.f_bfree))?,"free":to_bytes(disk.f_bavail)?}),
    )
}

fn now_ms() -> io::Result<u128> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis())
}

pub async fn sample_gpu() -> Value {
    gpu::sample(OsStr::new("nvidia-smi"), Duration::from_secs(2)).await
}

fn read_memory() -> io::Result<(u64, u64)> {
    let mut meminfo = String::new();
    File::open("/proc/meminfo")?
        .take(65_537)
        .read_to_string(&mut meminfo)?;
    if meminfo.len() > 65_536 {
        return Err(invalid());
    }
    memory(&meminfo)
}

/// Independent CPU baseline for each local resource view. Never resolves home paths or probes devices.
#[derive(Default)]
pub struct LocalSampler {
    previous: Option<(u64, u64)>,
}

impl LocalSampler {
    fn update_cpu(&mut self, current: Option<(u64, u64)>) -> Option<f64> {
        let previous = std::mem::replace(&mut self.previous, current);
        let ((old_total, old_idle), (total, idle)) = previous.zip(current)?;
        let total = total.checked_sub(old_total)?;
        let idle = idle.checked_sub(old_idle)?;
        (total != 0 && idle <= total).then(|| 100.0 * (total - idle) as f64 / total as f64)
    }

    pub fn sample(&mut self) -> io::Result<Value> {
        let result = (|| {
            let (total, used) = read_memory()?;
            let root = disk(Path::new("/"))?;
            let timestamp = now_ms()?;
            let cpu = self.update_cpu(cpu_ticks().ok());
            Ok(
                json!({"memoryTotal":total,"memoryUsed":used,"rootTotal":root["total"],
                "rootFree":root["free"],"rootUsed":root["used"],"sampledAt":timestamp,"cpuPercent":cpu}),
            )
        })();
        if result.is_err() {
            self.previous = None;
        }
        result
    }
}

fn cpu_ticks() -> io::Result<(u64, u64)> {
    let mut aggregate = String::new();
    BufReader::new(File::open("/proc/stat")?.take(1024)).read_line(&mut aggregate)?;
    if !aggregate.ends_with('\n') {
        return Err(invalid());
    }
    cpu(&aggregate)
}

pub fn sample() -> io::Result<Value> {
    let (cpu_total, cpu_idle) = cpu_ticks()?;
    let (memory_total, memory_used) = read_memory()?;
    let root = Path::new("/");
    let mut disks = vec![disk(root)?];
    if let Some(home) = std::env::home_dir()
        && fs::metadata(&home)?.dev() != fs::metadata(root)?.dev()
    {
        disks.push(disk(&home)?);
    }
    let sampled_at = now_ms()?;
    let resources = resources::sample(Path::new("/proc"), Path::new("/sys/fs/cgroup"));
    Ok(
        json!({"cpuTotal":cpu_total,"cpuIdle":cpu_idle,"memoryTotal":memory_total,"memoryUsed":memory_used,
        "disks":disks,"sampledAt":sampled_at,"resources":resources}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_percent_only_uses_two_consistent_samples() {
        let mut host = LocalSampler::default();
        for (ticks, expected) in [
            (Some((100, 80)), None),
            (Some((120, 95)), Some(25.0)),
            (Some((120, 95)), None),
            (Some((130, 110)), None),
            (Some((10, 4)), None),
            (Some((12, 4)), Some(100.0)),
            (None, None),
            (Some((20, 6)), None),
            (Some((22, 8)), Some(0.0)),
        ] {
            assert_eq!(host.update_cpu(ticks), expected);
        }
    }

    #[test]
    fn matches_v1_counter_units_without_double_counting_guest_ticks() {
        assert_eq!(cpu("cpu 1 2 3 4 5 6 7 8 1000 2000").unwrap(), (36, 9));
        assert!(cpu("cpu0 1 2 3 4 5 6 7 8").is_err());
        assert!(cpu("cpu 1 2 3 4").is_err());
        let legacy =
            "MemTotal: 100 kB\nMemFree: 10 kB\nBuffers: 15 kB\nCached: 20 kB\nSwapCached: 90 kB\n";
        assert_eq!(memory(legacy).unwrap(), (102_400, 56_320));
        assert_eq!(
            memory(&format!("{legacy}MemAvailable: 110 kB\n")).unwrap(),
            (102_400, 0)
        );
        assert!(memory("MemTotal: 100 pages").is_err());
    }
}
