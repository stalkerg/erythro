use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::fs;

#[cfg(target_os = "linux")]
fn kib(text: &str, field: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        line.strip_prefix(field)?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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
    tree_mb(std::process::id(), children, process_kib)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn sample_total_pss_mb() -> u64 {
    // macOS has no /proc PSS. Take a single RSS snapshot for the entire tree.
    std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,rss="])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map_or(0, |output| {
            ps_rss_mb(std::process::id(), &String::from_utf8_lossy(&output.stdout))
        })
}

#[cfg_attr(all(target_os = "linux", not(test)), expect(dead_code))]
fn ps_rss_mb(root: u32, text: &str) -> u64 {
    fn row(line: &str) -> Option<(u32, u32, u64)> {
        let mut fields = line.split_whitespace();
        let pid = fields.next()?.parse().ok()?;
        let parent = fields.next()?.parse().ok()?;
        let rss = fields.next()?.parse().ok()?;
        fields.next().is_none().then_some((pid, parent, rss))
    }

    let mut children = HashMap::<u32, Vec<u32>>::new();
    let mut rss = HashMap::new();
    for (pid, parent, kib) in text.lines().filter_map(row) {
        children.entry(parent).or_default().push(pid);
        rss.insert(pid, kib);
    }
    tree_mb(root, children, |pid| {
        rss.get(&pid).copied().unwrap_or_default()
    })
}

fn tree_mb(
    root: u32,
    mut children: HashMap<u32, Vec<u32>>,
    process_kib: impl Fn(u32) -> u64,
) -> u64 {
    let mut pending = vec![root];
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

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_exact_pss_and_rss_fields() {
        let sample = "SwapPss: 9999 kB\nPss_Anon: 10 kB\nPss:  1234 kB\nVmRSS:\t5000 kB";
        assert_eq!(kib(sample, "Pss:"), Some(1234));
        assert_eq!(kib(sample, "VmRSS:"), Some(5000));
        assert_eq!(kib("Pss_Anon: 9 kB", "Pss:"), None);
    }

    #[test]
    fn ps_counts_only_the_root_and_descendants_and_rounds_once() {
        let snapshot = "  12  11   64\n1 0 9999\n10\t1  800\n11 10 160\n13 10 1\n2 1 8192\n";
        assert_eq!(ps_rss_mb(10, snapshot), 2);
        assert_eq!(ps_rss_mb(11, snapshot), 1);
        assert_eq!(ps_rss_mb(99, snapshot), 0);
    }

    #[test]
    fn ps_skips_malformed_rows_and_handles_duplicate_or_cyclic_edges() {
        let snapshot = "PID PPID RSS\n\n1 2 512\n2 1 512\n2 1 512\n3 1 -1\n4 1\n5 1 90 extra\n";
        assert_eq!(ps_rss_mb(1, snapshot), 1);
        assert_eq!(ps_rss_mb(1, ""), 0);
    }

    #[test]
    fn includes_current_process() {
        #[cfg(target_os = "linux")]
        assert!(process_kib(std::process::id()) > 0);
        assert!(sample_total_pss_mb() > 0);
    }
}
