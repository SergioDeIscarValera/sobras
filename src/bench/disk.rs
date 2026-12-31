use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::Result;
use crate::report::Disk;

const LIMIT: u64 = 1 << 30;
const PATIENCE: Duration = Duration::from_secs(3);

/// Transfers that go around the cache of the system must be aligned to this.
#[derive(Clone, Copy)]
#[repr(C, align(4096))]
struct Page([u8; 4096]);

struct Block(Vec<Page>);

impl Block {
    /// Noise, so that a drive that compresses gains nothing.
    fn noise() -> Self {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut block = Self(vec![Page([0; 4096]); 1024]);
        for word in block.bytes().as_chunks_mut::<8>().0 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *word = state.to_le_bytes();
        }
        block
    }

    fn bytes(&mut self) -> &mut [u8] {
        let length = self.0.len() * size_of::<Page>();
        // SAFETY: a page is 4096 initialised bytes with no padding, and the pages are contiguous.
        unsafe { std::slice::from_raw_parts_mut(self.0.as_mut_ptr().cast(), length) }
    }
}

/// Removes the file however the measurement ends.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn uncached(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_DIRECT);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
        options.custom_flags(FILE_FLAG_NO_BUFFERING);
    }
    options
}

fn rate(bytes: u64, start: Instant) -> f64 {
    bytes as f64 / start.elapsed().as_secs_f64() / 1e9
}

fn write(mut file: File, block: &mut Block) -> Result<f64> {
    let start = Instant::now();
    let mut written = 0;
    while written < LIMIT && start.elapsed() < PATIENCE {
        file.write_all(block.bytes())?;
        written += block.bytes().len() as u64;
    }
    file.sync_all()?;
    Ok(rate(written, start))
}

fn read(mut file: File, block: &mut Block) -> Result<f64> {
    let start = Instant::now();
    let mut total = 0;
    while start.elapsed() < PATIENCE {
        match file.read(block.bytes())? {
            0 => break,
            count => total += count as u64,
        }
    }
    Ok(rate(total, start))
}

/// Writes up to 1 GiB in `folder`, reads it back and removes it.
pub fn measure(folder: &Path) -> Result<Disk> {
    let path = folder.join(format!("sobras-bench-{}.tmp", std::process::id()));
    let file = uncached(OpenOptions::new().write(true).create_new(true)).open(&path);
    let file = file.map_err(|error| match error.kind() {
        ErrorKind::InvalidInput => "this file system cannot go around the cache".into(),
        _ => format!("cannot write in {}: {error}", folder.display()),
    })?;
    let scratch = Scratch(path);
    let mut block = Block::noise();
    let write_gb_s = write(file, &mut block)?;
    let file = uncached(OpenOptions::new().read(true)).open(&scratch.0)?;
    Ok(Disk { write_gb_s, read_gb_s: read(file, &mut block)? })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_nothing_behind() {
        let folder = std::env::temp_dir().join(format!("sobras-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let measured = measure(&folder);
        let left = std::fs::read_dir(&folder).unwrap().count();
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(left, 0);
        if let Ok(disk) = measured {
            assert!(disk.write_gb_s > 0.0 && disk.read_gb_s > 0.0);
        }
    }

    #[test]
    fn says_which_folder_it_cannot_write_in() {
        let error = measure(Path::new("no-such-folder")).err().unwrap();
        assert!(error.to_string().contains("no-such-folder"));
    }
}
