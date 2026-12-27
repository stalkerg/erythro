use std::collections::{HashMap, HashSet};
use std::fs;

fn kib(text: &str, field: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        line.strip_prefix(field)?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })
}

fn process_kib(pid: u32) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
        .ok()
        .and_then(|s| kib(&s, "Pss:"))
        .or_else(|| {
            let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            kib(&status, "VmRSS:")
        })
        .unwrap_or_default()
}

pub(crate) fn sample_total_pss_mb() -> u64 {
    let mut children = HashMap::<u32, Vec<u32>>::new();
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse() else {
                continue;
            };
            let Ok(stat) = fs::read(entry.path().join("stat")) else {
                continue;
            };
            // The parenthesized comm field may itself contain whitespace and ')'.
            let text = String::from_utf8_lossy(&stat);
            if let Some((_, fields)) = text.rsplit_once(')')
                && let Some(parent) = fields
                    .split_whitespace()
                    .nth(1)
                    .and_then(|p| p.parse().ok())
            {
                children.entry(parent).or_default().push(pid);
            }
        }
    }
    let mut pending = vec![std::process::id()];
    let mut seen = HashSet::new();
    let mut total = 0;
    while let Some(pid) = pending.pop() {
        if seen.insert(pid) {
            total += process_kib(pid);
            if let Some(child_pids) = children.remove(&pid) {
                pending.extend(child_pids);
            }
        }
    }
    total.div_ceil(1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_exact_pss_and_rss_fields() {
        let sample = "SwapPss: 9999 kB\nPss_Anon: 10 kB\nPss:  1234 kB\nVmRSS:\t5000 kB";
        assert_eq!(kib(sample, "Pss:"), Some(1234));
        assert_eq!(kib(sample, "VmRSS:"), Some(5000));
        assert_eq!(kib("Pss_Anon: 9 kB", "Pss:"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn includes_current_process() {
        assert!(process_kib(std::process::id()) > 0);
        assert!(sample_total_pss_mb() > 0);
    }
}
