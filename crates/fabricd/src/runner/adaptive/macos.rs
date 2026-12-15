//! Use the interval report from top, never its first (since boot) sample.
//! A disk transfer count is not a measure of time blocked on I/O.
use super::Sample;

fn report(top: &str, pressure: &str) -> Sample {
    let mut rows = top
        .lines()
        .filter_map(|line| line.strip_prefix("CPU usage:"));
    let cpu_busy_pct = rows.nth(1).and_then(|row| {
        let idle = row
            .trim_end()
            .strip_suffix("% idle")?
            .split_ascii_whitespace()
            .next_back()?;
        // Round busy down, as on Linux. At 15.1% idle CPU is below 85%.
        let (whole, fraction) = idle.split_once('.').unwrap_or((idle, ""));
        if !fraction.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let round_up = u64::from(fraction.bytes().any(|b| b != b'0'));
        100u64.checked_sub(whole.parse::<u64>().ok()?.checked_add(round_up)?)
    });
    let memory_free_pct = pressure.lines().find_map(|line| {
        line.strip_prefix("System-wide memory free percentage: ")?
            .strip_suffix('%')?
            .parse::<u64>()
            .ok()
            .filter(|v| *v <= 100)
    });
    let network_packets = top.lines().rev().find_map(|line| {
        let row = line.strip_prefix("Networks: packets: ")?;
        let (rx, tx) = row.split_once(" in, ")?;
        rx.split_once('/')?
            .0
            .parse::<u64>()
            .ok()?
            .checked_add(tx.split_once('/')?.0.parse().ok()?)
    });
    Sample {
        cpu_busy_pct,
        memory_free_pct,
        network_packets,
        ..Sample::default()
    }
}

#[cfg(target_os = "macos")]
pub(super) async fn host() -> Sample {
    async fn command(program: &str, args: &[&str]) -> Option<String> {
        let output = tokio::process::Command::new(program)
            .args(args)
            .env_clear()
            .env("LC_ALL", "C")
            .kill_on_drop(true)
            .output()
            .await
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8(output.stdout).ok())?
    }
    let (top, pressure) = tokio::join!(
        command("/usr/bin/top", &["-l", "2", "-s", "1", "-n", "0"]),
        command("/usr/bin/memory_pressure", &["-Q"]),
    );
    report(
        top.as_deref().unwrap_or_default(),
        pressure.as_deref().unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_cpu_and_pressure_do_not_assume_io_wait() {
        let first = "CPU usage: 12.17% user, 3.13% sys, 84.70% idle ";
        let top = format!(
            "{first}\nCPU usage: 60.0% user, 30.0% sys, 10.0% idle \nNetworks: packets: 40/371G in, 39/396G out."
        );
        let s = report(&top, "System-wide memory free percentage: 56%");
        assert_eq!(s.cpu_busy_pct, Some(90));
        assert_eq!(
            report(&top.replace("10.0%", "15.1%"), "").cpu_busy_pct,
            Some(84)
        );
        assert_eq!(s.memory_free_pct, Some(56));
        assert_eq!(s.network_packets, Some(79));
        assert_eq!(s.io_wait_pct, None);
        assert_eq!(report(first, "").cpu_busy_pct, None);
        assert_eq!(report(&top, "").memory_free_pct, None);
    }
}
