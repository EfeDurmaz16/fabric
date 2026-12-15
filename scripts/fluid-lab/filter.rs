//! A reduced candidate filter, never used for real authorization.
#![forbid(unsafe_code)]
#![cfg_attr(simd, feature(portable_simd))]

mod workload;
use std::hint::black_box;
use workload::{CASES, Row, measure, required, row, scalar};

// Store disk as four bit planes. Each comparison handles 64 candidates.
struct Index {
    eligible: u64,
    disk: [u64; 4],
}

impl Index {
    fn build(row: &Row) -> Self {
        let mut index = Self {
            eligible: 0,
            disk: [0; 4],
        };
        for (c, &x) in row.iter().enumerate() {
            index.eligible |= u64::from(x & 7 == 0) << c;
            for (bit, plane) in index.disk.iter_mut().enumerate() {
                *plane |= u64::from((x >> (8 + bit)) & 1) << c;
            }
        }
        index
    }

    fn query(&self, need: u32) -> u64 {
        // From least to most significant bit, keep the previous result on ties.
        let mut enough = u64::MAX;
        for (bit, &plane) in self.disk.iter().enumerate() {
            if need & (1 << bit) == 0 {
                enough |= plane;
            } else {
                enough &= plane;
            }
        }
        self.eligible & enough
    }
}

#[cfg(simd)]
fn simd(row: &Row, need: u32) -> u64 {
    use std::simd::{
        cmp::{SimdPartialEq, SimdPartialOrd},
        u32x4,
    };
    let mut mask = 0;
    for (i, chunk) in row.chunks_exact(4).enumerate() {
        let x = u32x4::from_slice(chunk);
        let flags_clear = (x & u32x4::splat(7)).simd_eq(u32x4::splat(0));
        let free = (x >> 8) & u32x4::splat(15);
        let pass = flags_clear & free.simd_ge(u32x4::splat(need));
        mask |= pass.to_bitmask() << (4 * i);
    }
    mask
}

fn verify() {
    // The timing corpus repeats low bits. Exercise every predicate and
    // bit position independently, including all-pass and all-fail rows.
    for need in 0..16 {
        for x in 0..128 {
            let lane = (x & 7) | ((x >> 3) << 8);
            for r in [[lane; 64], std::array::from_fn(|c| lane ^ (c as u32 * 257))] {
                let expected = scalar(&r, need);
                assert_eq!(Index::build(&r).query(need), expected);
                #[cfg(simd)]
                assert_eq!(simd(&r, need), expected);
            }
        }
    }
}

fn bench<T>(name: &str, rows: &[T], expected: &[u64], filter: impl Fn(&T, u32) -> u64) {
    measure(name, expected, |masks| {
        for (j, (out, r)) in masks.iter_mut().zip(black_box(rows)).enumerate() {
            *out = filter(r, required(j));
        }
    });
}

fn main() {
    verify();
    for (n, _) in CASES {
        let rows: Vec<_> = (0..n).map(row).collect();
        let expected: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(j, r)| scalar(r, required(j)))
            .collect();
        bench("rust-scalar", &rows, &expected, scalar);
        bench("rust-bitset", &rows, &expected, |r, need| {
            Index::build(r).query(need)
        });
        let index: Vec<_> = rows.iter().map(Index::build).collect();
        bench("rust-bitset-query", &index, &expected, Index::query);
        #[cfg(simd)]
        bench("rust-simd", &rows, &expected, simd);
    }
}
