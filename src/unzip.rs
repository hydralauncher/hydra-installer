//! Unpacks Hydra Neo's release zip. The archive is checked against the signed
//! manifest's SHA-512 before it gets here, so this only has to read what
//! `Compress-Archive` writes: stored and deflated entries, Zip64 when large,
//! and `\` or `/` between folder names. Entries that would land outside the
//! destination are refused.
use miniz_oxide::{
    inflate::stream::{inflate, InflateState},
    DataFormat, MZError, MZFlush, MZStatus,
};
use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

const CHUNK: usize = 64 * 1024;

#[derive(Debug)]
pub struct Entry {
    /// The relative path, with `/` separators.
    pub name: String,
    method: u16,
    compressed: u64,
    pub size: u64,
    offset: u64,
}
impl Entry {
    pub fn is_dir(&self) -> bool {
        self.name.ends_with('/')
    }
}

fn bad(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}
fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap_or_default())
}

/// The archive's entries, from its central directory.
pub fn entries(file: &mut (impl Read + Seek)) -> io::Result<Vec<Entry>> {
    let len = file.seek(SeekFrom::End(0))?;
    // The end record is 22 bytes, followed by a comment of up to 64 KiB.
    let tail_len = len.min(22 + 0xFFFF);
    file.seek(SeekFrom::Start(len - tail_len))?;
    let mut tail = vec![0; tail_len as usize];
    file.read_exact(&mut tail)?;
    let end = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|&i| u32_at(&tail, i) == 0x0605_4b50)
        .ok_or_else(|| bad("not a zip file"))?;
    let mut count = u16_at(&tail, end + 10) as u64;
    let mut directory_size = u32_at(&tail, end + 12) as u64;
    let mut directory = u32_at(&tail, end + 16) as u64;
    if count == 0xFFFF || directory_size == 0xFFFF_FFFF || directory == 0xFFFF_FFFF {
        // Zip64: a locator just before the end record points at the real one.
        let locator = (len - tail_len) + end as u64;
        if locator < 20 {
            return Err(bad("truncated Zip64 locator"));
        }
        file.seek(SeekFrom::Start(locator - 20))?;
        let mut l = [0; 20];
        file.read_exact(&mut l)?;
        if u32_at(&l, 0) != 0x0706_4b50 {
            return Err(bad("missing Zip64 locator"));
        }
        file.seek(SeekFrom::Start(u64_at(&l, 8)))?;
        let mut r = [0; 56];
        file.read_exact(&mut r)?;
        if u32_at(&r, 0) != 0x0606_4b50 {
            return Err(bad("missing Zip64 end record"));
        }
        count = u64_at(&r, 32);
        directory_size = u64_at(&r, 40);
        directory = u64_at(&r, 48);
    }
    if directory.saturating_add(directory_size) > len || count > directory_size / 46 + 1 {
        return Err(bad("central directory out of range"));
    }
    file.seek(SeekFrom::Start(directory))?;
    let mut d = vec![0; directory_size as usize];
    file.read_exact(&mut d)?;
    let mut list = Vec::with_capacity(count as usize);
    let mut i = 0;
    for _ in 0..count {
        if i + 46 > d.len() || u32_at(&d, i) != 0x0201_4b50 {
            return Err(bad("corrupt central directory"));
        }
        let flags = u16_at(&d, i + 8);
        let method = u16_at(&d, i + 10);
        let mut compressed = u32_at(&d, i + 20) as u64;
        let mut size = u32_at(&d, i + 24) as u64;
        let name_len = u16_at(&d, i + 28) as usize;
        let extra_len = u16_at(&d, i + 30) as usize;
        let comment_len = u16_at(&d, i + 32) as usize;
        let mut offset = u32_at(&d, i + 42) as u64;
        let name_end = i + 46 + name_len;
        let extra_end = name_end + extra_len;
        if extra_end + comment_len > d.len() {
            return Err(bad("corrupt central directory"));
        }
        if flags & 1 != 0 {
            return Err(bad("encrypted entries are not supported"));
        }
        // Zip64 extra field: only the values that overflowed, in this order.
        let mut e = name_end;
        while e + 4 <= extra_end {
            let (id, n) = (u16_at(&d, e), u16_at(&d, e + 2) as usize);
            let field_end = (e + 4 + n).min(extra_end);
            let mut f = e + 4;
            if id == 1 {
                for value in [&mut size, &mut compressed, &mut offset] {
                    if *value == 0xFFFF_FFFF && f + 8 <= field_end {
                        *value = u64_at(&d, f);
                        f += 8;
                    }
                }
            }
            e += 4 + n;
        }
        let name = String::from_utf8_lossy(&d[i + 46..name_end]).replace('\\', "/");
        list.push(Entry {
            name,
            method,
            compressed,
            size,
            offset,
        });
        i = extra_end + comment_len;
    }
    Ok(list)
}

/// `name` as a path inside the destination, or `None` when it would escape
/// it (absolute, a drive, `..`) or names an alternate data stream.
pub fn safe_path(name: &str) -> Option<PathBuf> {
    let trimmed = name.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains(':') {
        return None;
    }
    let path = Path::new(trimmed);
    path.components()
        .all(|c| matches!(c, Component::Normal(_)))
        .then(|| path.to_path_buf())
}

/// Unpacks `zip` into `dest`, reporting `(unpacked, total)` bytes. Returns
/// early with `Interrupted` once `cancel` is set, also in the middle of an
/// entry: a large file is not written to its end first.
pub fn extract(
    zip: &Path,
    dest: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64, u64),
) -> io::Result<()> {
    let mut file = BufReader::with_capacity(CHUNK, File::open(zip)?);
    let list = entries(&mut file)?;
    let total: u64 = list.iter().map(|e| e.size).sum();
    let mut done = 0;
    let mut input = vec![0; CHUNK];
    let mut output = vec![0; CHUNK];
    for entry in &list {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        let relative = safe_path(&entry.name)
            .ok_or_else(|| bad(format!("unsafe path in the zip: {}", entry.name)))?;
        let out = dest.join(relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // The local header repeats the name and has its own extra field.
        file.seek(SeekFrom::Start(entry.offset))?;
        let mut header = [0; 30];
        file.read_exact(&mut header)?;
        if u32_at(&header, 0) != 0x0403_4b50 {
            return Err(bad(format!("corrupt local header: {}", entry.name)));
        }
        let skip = u16_at(&header, 26) as i64 + u16_at(&header, 28) as i64;
        file.seek(SeekFrom::Current(skip))?;
        let mut writer = File::create(&out)?;
        let mut data = (&mut file).take(entry.compressed);
        let written = match entry.method {
            0 => copy_to(&mut data, &mut writer, &mut input, cancel)?,
            8 => inflate_to(&mut data, &mut writer, &mut input, &mut output, cancel)?,
            m => return Err(bad(format!("unsupported compression {m}: {}", entry.name))),
        };
        if written != entry.size {
            return Err(bad(format!("size mismatch: {}", entry.name)));
        }
        writer.flush()?;
        done += entry.size;
        progress(done, total);
    }
    Ok(())
}

/// Copies a stored entry, a chunk at a time, until `cancel` is set.
fn copy_to(
    data: &mut impl Read,
    writer: &mut impl Write,
    buffer: &mut [u8],
    cancel: &AtomicBool,
) -> io::Result<u64> {
    let mut written = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        let n = data.read(buffer)?;
        if n == 0 {
            return Ok(written);
        }
        writer.write_all(&buffer[..n])?;
        written += n as u64;
    }
}
/// Inflates a deflated entry, a chunk at a time, until `cancel` is set.
fn inflate_to(
    data: &mut impl Read,
    writer: &mut impl Write,
    input: &mut [u8],
    output: &mut [u8],
    cancel: &AtomicBool,
) -> io::Result<u64> {
    let mut state = InflateState::new_boxed(DataFormat::Raw);
    let (mut start, mut end, mut written) = (0, 0, 0u64);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        if start == end {
            end = data.read(input)?;
            start = 0;
        }
        let result = inflate(&mut state, &input[start..end], output, MZFlush::None);
        start += result.bytes_consumed;
        writer.write_all(&output[..result.bytes_written])?;
        written += result.bytes_written as u64;
        match result.status {
            Ok(MZStatus::StreamEnd) => return Ok(written),
            Ok(_) => {}
            // No progress: more input is needed, and there is none left.
            Err(MZError::Buf) if end == 0 => return Err(bad("truncated deflate stream")),
            Err(MZError::Buf) => {}
            Err(e) => return Err(bad(format!("invalid deflate stream: {e:?}"))),
        }
        if start == end && result.bytes_written == 0 && end == 0 {
            return Err(bad("truncated deflate stream"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A minimal zip with the given (name, data, deflate) entries.
    fn zip(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut directory = Vec::new();
        for (name, data, deflate) in files {
            let packed = if *deflate {
                miniz_oxide::deflate::compress_to_vec(data, 6)
            } else {
                data.to_vec()
            };
            let offset = out.len() as u32;
            let method: u16 = if *deflate { 8 } else { 0 };
            let mut header = Vec::new();
            header.extend(0x0403_4b50u32.to_le_bytes());
            header.extend([20, 0, 0, 0]);
            header.extend(method.to_le_bytes());
            header.extend([0; 8]);
            header.extend((packed.len() as u32).to_le_bytes());
            header.extend((data.len() as u32).to_le_bytes());
            header.extend((name.len() as u16).to_le_bytes());
            header.extend(0u16.to_le_bytes());
            out.extend(&header);
            out.extend(name.as_bytes());
            out.extend(&packed);
            directory.extend(0x0201_4b50u32.to_le_bytes());
            directory.extend([20, 0, 20, 0, 0, 0]);
            directory.extend(method.to_le_bytes());
            directory.extend([0; 8]);
            directory.extend((packed.len() as u32).to_le_bytes());
            directory.extend((data.len() as u32).to_le_bytes());
            directory.extend((name.len() as u16).to_le_bytes());
            directory.extend([0; 12]);
            directory.extend(offset.to_le_bytes());
            directory.extend(name.as_bytes());
        }
        let start = out.len() as u32;
        out.extend(&directory);
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0; 4]);
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((directory.len() as u32).to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend([0; 2]);
        out
    }

    #[test]
    fn unpacks_stored_and_deflated_entries() {
        let big: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let bytes = zip(&[
            ("Hydra Neo\\Hydra Neo.exe", b"MZ fixture", false),
            ("Hydra Neo\\lib\\data.bin", &big, true),
        ]);
        let dir = crate::platform::temporary_dir("unzip-test").unwrap();
        let archive = dir.join("package.zip");
        std::fs::write(&archive, &bytes).unwrap();
        let dest = dir.join("out");
        let mut last = (0, 0);
        extract(&archive, &dest, &AtomicBool::new(false), |d, t| {
            last = (d, t)
        })
        .unwrap();
        assert_eq!(
            std::fs::read(dest.join("Hydra Neo/Hydra Neo.exe")).unwrap(),
            b"MZ fixture"
        );
        assert_eq!(
            std::fs::read(dest.join("Hydra Neo/lib/data.bin")).unwrap(),
            big
        );
        assert_eq!(last, (300_010, 300_010));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stops_inside_an_entry_when_cancelled() {
        /// Hands out a little at a time, and cancels on the first read.
        struct Trip<'a>(&'a [u8], &'a AtomicBool);
        impl Read for Trip<'_> {
            fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
                self.1.store(true, Ordering::Relaxed);
                let n = b.len().min(1024).min(self.0.len());
                b[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let big: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let packed = miniz_oxide::deflate::compress_to_vec(&big, 6);
        let (mut input, mut output) = (vec![0; CHUNK], vec![0; CHUNK]);
        for deflated in [false, true] {
            let cancel = AtomicBool::new(false);
            let mut out = Vec::new();
            let result = if deflated {
                let mut data = Trip(&packed, &cancel);
                inflate_to(&mut data, &mut out, &mut input, &mut output, &cancel)
            } else {
                copy_to(&mut Trip(&big, &cancel), &mut out, &mut input, &cancel)
            };
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert!(out.len() < big.len(), "{deflated}: {}", out.len());
        }
    }

    #[test]
    fn refuses_paths_outside_the_destination() {
        assert!(safe_path("Hydra Neo/Hydra Neo.exe").is_some());
        for name in [
            "../evil.exe",
            "/abs",
            "C:/x",
            "a/../../b",
            "file.txt:stream",
            "",
        ] {
            assert!(safe_path(name).is_none(), "{name}");
        }
        let bytes = zip(&[("..\\evil.txt", b"x", false)]);
        let dir = crate::platform::temporary_dir("unzip-evil").unwrap();
        std::fs::write(dir.join("p.zip"), &bytes).unwrap();
        let result = extract(
            &dir.join("p.zip"),
            &dir.join("out"),
            &AtomicBool::new(false),
            |_, _| {},
        );
        assert!(result.is_err());
        assert!(!dir.join("evil.txt").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_corrupt_archives() {
        assert!(entries(&mut Cursor::new(b"not a zip".to_vec())).is_err());
        let mut bytes = zip(&[("a.bin", &[7; 5000], true)]);
        // Break the deflate data.
        for b in &mut bytes[40..60] {
            *b = 0xFF;
        }
        let dir = crate::platform::temporary_dir("unzip-bad").unwrap();
        std::fs::write(dir.join("p.zip"), &bytes).unwrap();
        assert!(extract(
            &dir.join("p.zip"),
            &dir.join("out"),
            &AtomicBool::new(false),
            |_, _| {}
        )
        .is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
