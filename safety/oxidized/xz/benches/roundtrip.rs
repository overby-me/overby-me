//! Throughput benchmarks for `oxidized-xz`.
//!
//! Measures the time to compress and decompress a fixed payload at
//! every preset level the CLI exposes. Run with:
//!
//! ```text
//! cargo bench -p oxidized-xz
//! ```
//!
//! The benchmarks are intentionally small (256 KiB) so they run in
//! a few seconds; bump `PAYLOAD_BYTES` for a more realistic
//! throughput measurement against system `xz`.

use criterion::{Criterion, Throughput, criterion_group, criterion_main};

use oxidized_xz::codec::{pack, unpack_all};
use oxidized_xz::options::{Format, Options};

const PAYLOAD_BYTES: usize = 256 * 1024;

fn make_payload() -> Vec<u8> {
    // Mildly compressible data: a counter pattern. Pure random
    // would basically test memory bandwidth; pure zeros would test
    // best-case ratio. The counter is somewhere in between and is
    // the same "synthetic but realistic" pattern xz's own bench
    // scripts use.
    (0..PAYLOAD_BYTES)
        .map(|i| ((i.wrapping_mul(1103515245).wrapping_add(12345)) >> 16) as u8)
        .collect()
}

fn packed(payload: &[u8], level: u32) -> Vec<u8> {
    let mut options = Options::defaults_for("xz");
    options.level = level;
    let mut file = Vec::with_capacity(payload.len());
    pack(payload, &mut file, Format::Xz, &options.packing().unwrap()).unwrap();
    file
}

fn bench_compress(c: &mut Criterion) {
    let payload = make_payload();
    let mut group = c.benchmark_group("compress");
    group.throughput(Throughput::Bytes(payload.len() as u64));
    for level in [0u32, 3, 6, 9] {
        group.bench_function(format!("xz/preset-{level}"), |b| {
            b.iter(|| packed(&payload, level));
        });
    }
    group.finish();
}

fn bench_decompress(c: &mut Criterion) {
    let payload = make_payload();
    let mut group = c.benchmark_group("decompress");
    group.throughput(Throughput::Bytes(payload.len() as u64));
    for level in [0u32, 3, 6, 9] {
        let compressed = packed(&payload, level);
        group.bench_function(format!("xz/preset-{level}"), |b| {
            b.iter(|| unpack_all(&compressed).unwrap());
        });
    }
    group.finish();
}

criterion_group!(benches, bench_compress, bench_decompress);
criterion_main!(benches);
