//! Frozen kernel v1. Each batch starts again at job zero.
use std::hint::black_box;
use std::time::Instant;

pub const CASES: [(usize, u64); 3] = [
    (100, 0x14a9_0c19_0a97_8180),
    (1000, 0xa0c0_5ef7_244a_db80),
    (10000, 0xbd70_65ee_e6fa_a600),
];

pub type Row = [u32; 64];

pub fn row(job: usize) -> Row {
    std::array::from_fn(|c| ((job * 64 + c + 1) as u32).wrapping_mul(2_654_435_761))
}

pub fn required(job: usize) -> u32 {
    2 + (job % 8) as u32
}

pub fn scalar(row: &Row, need: u32) -> u64 {
    let mut mask = 0;
    for (c, &x) in row.iter().enumerate() {
        let pass = (x & 7 == 0) & (((x >> 8) & 15) >= need);
        mask |= u64::from(pass) << c;
    }
    mask
}

pub fn measure(method: &str, expected: &[u64], mut batch: impl FnMut(&mut [u64])) {
    let jobs = expected.len();
    let mut masks = vec![0; jobs];
    let mut times = [0; 101];
    let checksum = expected.iter().enumerate().fold(0u64, |acc, (j, &mask)| {
        acc.wrapping_add(mask.wrapping_mul(j as u64 + 1))
    });
    assert!(CASES.contains(&(jobs, checksum)));
    for _ in 0..5 {
        batch(black_box(&mut masks));
        assert_eq!(masks, expected);
    }
    for elapsed in &mut times {
        masks.fill(u64::MAX);
        let start = Instant::now();
        batch(black_box(&mut masks));
        black_box(&masks);
        *elapsed = start.elapsed().as_nanos();
        assert_eq!(masks, expected);
    }
    times.sort_unstable();
    let [median, p95, p99] = [50, 95, 99].map(|i| times[i]);
    println!(
        r#"{{"method":"{method}","jobs":{jobs},"checksum":"{checksum:016x}","p50_ns":{median},"p95_ns":{p95},"p99_ns":{p99},"samples":101,"warmups":5}}"#
    );
}
