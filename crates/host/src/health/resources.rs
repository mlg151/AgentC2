use serde_json::{Map, Value, json};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Component, Path},
};

fn read(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    File::open(path)?.take(16_385).read_to_string(&mut text)?;
    if text.len() > 16_384 {
        return Err(super::invalid());
    }
    Ok(text)
}

fn pressure_file(text: &str) -> Option<Value> {
    let mut lines = Map::new();
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(kind) = fields.next() else { continue };
        let mut values = Map::new();
        for field in fields {
            let (key, value) = field.split_once('=')?;
            let value: f64 = value.parse().ok()?;
            if !value.is_finite() || value < 0.0 {
                return None;
            }
            values.insert(key.into(), json!(value));
        }
        lines.insert(kind.into(), Value::Object(values));
    }
    Some(Value::Object(lines))
}

fn pressure(directory: &Path, suffix: &str) -> Value {
    Value::Object(
        ["cpu", "memory", "io"]
            .into_iter()
            .map(|name| {
                let value = read(&directory.join(format!("{name}{suffix}")))
                    .ok()
                    .and_then(|text| pressure_file(&text));
                (name.into(), value.unwrap_or(Value::Null))
            })
            .collect(),
    )
}

fn group(proc: &Path, root: &Path) -> io::Result<std::path::PathBuf> {
    let membership = read(&proc.join("self/cgroup"))?;
    let membership = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(super::invalid)?;
    let path = Path::new(membership);
    let relative = path.strip_prefix("/").map_err(|_| super::invalid())?;
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(super::invalid());
    }
    let directory = root.join(relative);
    // A namespace may report an unresolvable path; do not fall back to the host root.
    if directory.canonicalize()? != directory || !directory.is_dir() {
        return Err(super::invalid());
    }
    Ok(directory)
}

fn limit_file(path: &Path, optional: bool) -> io::Result<Option<String>> {
    match read(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if optional && error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn memory(dir: &Path, root: bool) -> io::Result<Option<(u64, Option<u64>)>> {
    let Some(limit) = limit_file(&dir.join("memory.max"), root)? else {
        return Ok(None);
    };
    if limit.trim() == "max" {
        return Ok(None);
    }
    let limit: u64 = limit.trim().parse().map_err(|_| super::invalid())?;
    let current = read(&dir.join("memory.current"))
        .ok()
        .and_then(|text| text.trim().parse().ok());
    Ok(Some((
        limit,
        current.map(|bytes| limit.saturating_sub(bytes)),
    )))
}

fn cpu(dir: &Path, root: bool) -> io::Result<Option<f64>> {
    let Some(limit) = limit_file(&dir.join("cpu.max"), root)? else {
        return Ok(None);
    };
    let fields: Vec<_> = limit.split_ascii_whitespace().collect();
    let [quota, period] = fields.as_slice() else {
        return Err(super::invalid());
    };
    let period: u64 = period.parse().map_err(|_| super::invalid())?;
    if period == 0 {
        return Err(super::invalid());
    }
    if *quota == "max" {
        return Ok(None);
    }
    let quota: u64 = quota.parse().map_err(|_| super::invalid())?;
    Ok(Some(quota as f64 / period as f64))
}

fn status(known: bool, limited: bool) -> &'static str {
    match (known, limited) {
        (false, _) => "unknown",
        (true, true) => "limited",
        (true, false) => "unlimited",
    }
}

pub(super) fn sample(proc: &Path, root: &Path) -> Value {
    let mut result = json!({"status":"unknown","version":null,"reason":null,
        "memoryLimitBytes":null,"memoryHeadroomBytes":null,"memoryLimitStatus":"unknown",
        "cpuLimitCores":null,"cpuLimitStatus":"unknown","pressure":pressure(&proc.join("pressure"), ""),"groupPressure":null});
    let root = match root
        .canonicalize()
        .and_then(|root| fs::metadata(root.join("cgroup.controllers")).map(|_| root))
    {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            result["status"] = json!("unsupported");
            result["reason"] =
                json!("cgroup v2 is unavailable; host pressure may still be reported");
            return result;
        }
        Err(_) => {
            result["reason"] = json!("Cgroup mount is unavailable");
            return result;
        }
    };
    let Ok(group) = group(proc, &root) else {
        result["reason"] = json!("Cgroup membership is unavailable");
        return result;
    };
    let (mut limit, mut headroom, mut cores) = (None::<u64>, None::<u64>, None::<f64>);
    let (mut memory_known, mut cpu_known) = (true, true);
    for dir in group.ancestors() {
        let at_root = dir == root;
        match memory(dir, at_root) {
            Ok(Some((bytes, free))) => {
                limit = Some(limit.map_or(bytes, |old| old.min(bytes)));
                if let Some(free) = free {
                    headroom = Some(headroom.map_or(free, |old| old.min(free)));
                } else {
                    memory_known = false;
                }
            }
            Ok(None) => (),
            Err(_) => memory_known = false,
        }
        match cpu(dir, at_root) {
            Ok(Some(value)) => cores = Some(cores.map_or(value, |old| old.min(value))),
            Ok(None) => (),
            Err(_) => cpu_known = false,
        }
        if at_root {
            break;
        }
    }
    result["status"] = json!("reported");
    result["version"] = json!(2);
    result["groupPressure"] = pressure(&group, ".pressure");
    result["memoryLimitBytes"] = json!(limit);
    result["memoryHeadroomBytes"] = json!(headroom);
    result["memoryLimitStatus"] = json!(status(memory_known, limit.is_some()));
    result["cpuLimitCores"] = json!(cores);
    result["cpuLimitStatus"] = json!(status(cpu_known, cores.is_some()));
    if !memory_known || !cpu_known {
        result["reason"] = json!(
            "Some ancestor limits are unavailable; reported limits are not proof of full headroom"
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_v1_ancestor_limits_and_keeps_host_pressure_on_unsupported_or_unknown_groups() {
        let fixture = tempfile::tempdir().unwrap();
        let proc = fixture.path().join("proc");
        let root = fixture.path().join("cgroup");
        let child = root.join("parent/child");
        for (path, text) in [
            (proc.join("self/cgroup"), "0::/parent/child\n"),
            (
                proc.join("pressure/cpu"),
                "some avg10=1.25 avg60=0.5 avg300=0.1 total=123\n",
            ),
            (child.join("memory.max"), "800\n"),
            (child.join("memory.current"), "100\n"),
            (child.join("cpu.max"), "max 100000\n"),
            (
                child.join("io.pressure"),
                "full avg10=0.0 avg60=0.0 avg300=0.0 total=42\n",
            ),
            (root.join("parent/memory.max"), "1000\n"),
            (root.join("parent/memory.current"), "950\n"),
            (root.join("parent/cpu.max"), "150000 100000\n"),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let unsupported = sample(&proc, &root);
        assert_eq!(unsupported["status"], "unsupported");
        assert_eq!(unsupported["pressure"]["cpu"]["some"]["avg10"], 1.25);
        fs::write(root.join("cgroup.controllers"), "cpu memory io\n").unwrap();
        let reported = sample(&proc, &root);
        assert_eq!(reported["status"], "reported");
        assert_eq!(reported["memoryLimitBytes"], 800);
        assert_eq!(reported["memoryHeadroomBytes"], 50);
        assert_eq!(reported["cpuLimitCores"], 1.5);
        assert_eq!(reported["cpuLimitStatus"], "limited");
        assert_eq!(reported["groupPressure"]["io"]["full"]["total"], 42.0);
        fs::write(child.join("cpu.max"), "1000 0\n").unwrap();
        fs::write(child.join("memory.current"), "unavailable\n").unwrap();
        let partial = sample(&proc, &root);
        assert_eq!(partial["memoryLimitStatus"], "unknown");
        assert_eq!(partial["memoryLimitBytes"], 800);
        assert_eq!(partial["memoryHeadroomBytes"], 50);
        assert_eq!(partial["cpuLimitStatus"], "unknown");
        assert_eq!(partial["cpuLimitCores"], 1.5);
        fs::write(proc.join("self/cgroup"), "0::/parent/../..\n").unwrap();
        let unknown = sample(&proc, &root);
        assert_eq!(unknown["status"], "unknown");
        assert_eq!(unknown["pressure"], reported["pressure"]);
        assert!(unknown["groupPressure"].is_null());
    }
}
