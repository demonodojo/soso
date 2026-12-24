//! How many extents a real root would need: `extents IMAGE FIRST_LBA SECTORS`.
//! Read only. For several mapping sizes, since the pool keeps them all in RAM
//! and writes them at every commit.
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use std::os::unix::fs::FileExt;

struct Part { file: std::fs::File, first: u64, blocks: u64 }
impl BlockDevice for Part {
    fn block_count(&self) -> u64 { self.blocks }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> {
        if b >= self.blocks { return Err(BlockError::OutOfRange); }
        self.file.read_exact_at(out, self.first * 512 + b * BLOCK_SIZE as u64).map_err(|_| BlockError::Io)
    }
    fn write_block(&mut self, _: u64, _: &Block) -> Result<(), BlockError> { Err(BlockError::Io) }
    fn flush(&mut self) -> Result<(), BlockError> { Ok(()) }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let number = |i: usize| args[i].parse::<u64>().expect("number");
    let mut dev = Part { file: std::fs::File::open(&args[1]).expect("image"), first: number(2), blocks: number(3) / 8 };
    let live = sosofs::live::live_ranges(&mut dev).expect("live ranges");
    let used: u64 = live.iter().map(|r| r.1).sum();
    println!("{} MiB in use of {}", used / 256, dev.blocks / 256);
    for unit in [1u64, 16, 64, 256, 512] {
        // Whole units that hold anything in use, merged when contiguous.
        let (mut extents, mut units, mut end) = (0u64, 0u64, 0u64);
        for &(start, count) in &live {
            let (a, b) = ((start / unit).max(end), (start + count).div_ceil(unit));
            if a >= b { continue; }
            if a > end || extents == 0 { extents += 1; }
            units += b - a;
            end = b;
        }
        println!("unit {:>5} KiB: {extents:>6} extents, {:>6} MiB mapped", unit * 4, units * unit / 256);
    }
}
