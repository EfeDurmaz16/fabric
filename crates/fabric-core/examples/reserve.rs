//! Print the policy timer for an external scheduler with verified durations.
use fabric_core::managed::launch::AutoPolicy;
use std::io::Write;

fn samples(text: &str) -> Result<Vec<u64>, String> {
    text.split(',')
        .filter(|v| !v.is_empty())
        .take(16)
        .map(|n| n.parse::<u64>().map_err(|e| e.to_string()))
        .collect()
}

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args().collect();
    let [_, policy, demand, lead] = args.as_slice() else {
        return Err("expected policy, demand and lead samples in ms".into());
    };
    let delay = policy
        .parse::<AutoPolicy>()?
        .reserve_ms(&samples(demand)?, &samples(lead)?, None);
    writeln!(
        std::io::stdout(),
        "{}",
        delay.map_or_else(|| "on-demand".to_string(), |ms| ms.to_string())
    )
    .map_err(|e| e.to_string())
}
