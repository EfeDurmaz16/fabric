//! Linux host totals. The guest fields are already counted in user and nice.
#[cfg(target_os = "linux")]
use super::Sample;

fn ticks(stat: &str) -> Option<[u64; 8]> {
    let mut fields = stat.lines().next()?.split_ascii_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let mut values = [0; 8];
    for value in &mut values {
        *value = fields.next()?.parse().ok()?;
    }
    Some(values)
}

fn cpu(first: &str, second: &str) -> Option<(u64, u64)> {
    let mut delta = ticks(second)?;
    for (end, start) in delta.iter_mut().zip(ticks(first)?) {
        *end = end.checked_sub(start)?;
    }
    let total = delta.iter().copied().try_fold(0u64, u64::checked_add)?;
    let busy = total - delta[3] - delta[4];
    Some((
        busy.checked_mul(100)?.checked_div(total)?,
        delta[4].checked_mul(100)? / total,
    ))
}

fn memory(info: &str) -> Option<u64> {
    let kb = |key| {
        info.lines().find_map(|line| {
            let mut fields = line.strip_prefix(key)?.split_ascii_whitespace();
            let value = fields.next()?.parse::<u64>().ok()?;
            (fields.next()? == "kB").then_some(value)
        })
    };
    let (free, total) = (kb("MemAvailable:")?, kb("MemTotal:")?);
    if free > total {
        return None;
    }
    free.checked_mul(100)?.checked_div(total)
}

fn packets(net: &str) -> Option<u64> {
    let mut sum = None;
    for line in net.lines().skip(2) {
        let (_, counters) = line.rsplit_once(':')?;
        let mut fields = counters.split_ascii_whitespace();
        let rx: u64 = fields.nth(1)?.parse().ok()?;
        let tx = fields.nth(7)?.parse().ok()?;
        sum = Some(rx.checked_add(tx)?.checked_add(sum.unwrap_or(0))?);
    }
    sum
}

#[cfg(target_os = "linux")]
pub(super) async fn host() -> Sample {
    use tokio::fs::read_to_string;
    let first = read_to_string("/proc/stat").await.unwrap_or_default();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let second = read_to_string("/proc/stat").await.unwrap_or_default();
    let usage = cpu(&first, &second);
    Sample {
        cpu_busy_pct: usage.map(|v| v.0),
        io_wait_pct: usage.map(|v| v.1),
        memory_free_pct: read_to_string("/proc/meminfo")
            .await
            .ok()
            .as_deref()
            .and_then(memory),
        network_packets: read_to_string("/proc/net/dev")
            .await
            .ok()
            .as_deref()
            .and_then(packets),
        ..Sample::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iowait_is_distinct_from_busy_and_guest_is_not_counted_twice() {
        let a = "cpu  10 20 30 40 50 60 70 80 10 20";
        let b = "cpu  40 20 40 60 90 60 70 80 40 20";
        assert_eq!(cpu(a, b), Some((40, 40)));
        assert_eq!(cpu(b, a), None);
        assert_eq!(cpu(a, a), None);
        assert_eq!(cpu("cpu 10", b), None);
    }

    #[test]
    fn memory_and_network_preserve_unknowns() {
        assert_eq!(
            memory("MemTotal: 4000 kB\nMemFree: 50 kB\nMemAvailable: 800 kB"),
            Some(20)
        );
        assert_eq!(memory("MemTotal: 0 kB\nMemAvailable: 0 kB"), None);
        assert_eq!(
            packets(
                "header\nheader\neth0: 100 3 0 0 0 0 0 0 200 5 0 0 0 0 0 0\nlo: 1 2 0 0 0 0 0 0 1 2"
            ),
            Some(12)
        );
        assert_eq!(packets("header\nheader\neth0: 100 3"), None);
    }
}
